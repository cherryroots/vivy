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

use std::path::Path;

use anyhow::Context as _;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{ReplyFile, ToolConcurrency, ToolDef, ToolReply};
use crate::core::{Asker, BotCtx, Feature, Result, Stat, user_error};
use crate::util::agy::{
    AgyClient, AgyRunRequest, DEFAULT_TIMEOUT_SECS, MAX_OUTPUT_FILES, MAX_TIMEOUT_SECS,
    MIN_TIMEOUT_SECS, StagedInput, validate_conversation_id, validate_effort,
};
use crate::util::discord::UserId;
use crate::util::media::{
    ModelImage, StageAttachmentLimits, image_mime_for, stage_discord_attachments,
};
use crate::util::pages::{self, PageCaller, PageFile, PageStore};
use crate::util::sandbox::{SandboxClient, sanitize_rel_path, workspace_id_for};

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
            owner_id: None,
            url: None,
            socket: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            model: None,
            effort: None,
            pages_dir: None,
            pages_base_url: None,
            page_ttl_days: None,
            max_page_bytes: None,
        }
    }
}

impl Settings {
    fn client(&self) -> AgyClient {
        AgyClient::from_config(self.url.as_deref(), self.socket.as_deref())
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
            description: "Owner-only Antigravity worker (`agy` on an isolated worker VM with its own multi-step loop, Python 3.12 data/chart venv, web research, own worker cache, and skills). \
Requires `owner=\"true\"` (or an owner-authored routine); non-owners are refused (use `sandbox_run` for them). \
Prefer delegating heavy owner tasks in ONE call: building/updating `pages.kirei.moe` dashboards, analyzing Sheets/CSVs/PDFs, charts, deep web research, or data pipelines. \
Files written to `out/` attach to Discord automatically (or persist into sandbox `/workspace` via `save_outputs_to_workspace`); `out/page/index.html` auto-publishes/updates when `publish_page_title` or `update_page_id` is set.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Self-contained brief (URLs, goals, desired outputs in `out/` or `out/page/index.html`)."
                    },
                    "include_attachments": {
                        "type": "boolean",
                        "description": "Stage attachments from the owner's message (and replied-to message) into `inputs/`."
                    },
                    "message_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Extra channel message IDs whose attachments to stage into `inputs/`."
                    },
                    "workspace_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Relative paths under sandbox `/workspace` (e.g. `\"voice/narration.mp3\"`, `\"music/song.mp3\"`, `\"art/hero.png\"`) to stage into `inputs/`."
                    },
                    "save_outputs_to_workspace": {
                        "type": "string",
                        "description": "Optional relative directory under sandbox `/workspace` (e.g. `\"agy/report\"`) where all `out/` files are also saved (preserves files larger than Discord's upload limit)."
                    },
                    "publish_page_title": {
                        "type": "string",
                        "description": "Publish `out/page/` (needs `index.html`) as a new `pages.kirei.moe` page with this title."
                    },
                    "publish_page_slug": {
                        "type": "string",
                        "description": "Optional short URL slug prefix when creating a new page with `publish_page_title`."
                    },
                    "update_page_id": {
                        "type": "string",
                        "description": "Overwrite an existing `pages.kirei.moe` page in place at its same URL with `out/page/`."
                    },
                    "pin_page": {
                        "type": "boolean",
                        "description": "Pin the published/updated page (disable 30-day expiry)."
                    },
                    "resume_conversation_id": {
                        "type": "string",
                        "description": "Previous `conversation_id` to continue that session."
                    },
                    "effort": {
                        "type": "string",
                        "enum": ["low", "medium", "high", "xhigh", "max"],
                        "description": "Optional reasoning effort override."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Timeout in seconds (15–600, default 300)."
                    },
                    "inspect_images": {
                        "type": "boolean",
                        "description": "Return <=2 generated PNG/JPG/WebP outputs visually to you (default false)."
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

    fn dynamic_tool_status(&self, tool: &str, args: &Value) -> Option<String> {
        if tool != TOOL_TASK {
            return None;
        }
        let trimmed = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(id) = trimmed("update_page_id") {
            let label = trimmed("publish_page_title").unwrap_or(id);
            return Some(format!(
                "🚀 Antigravity updating “{}”…",
                crate::util::shorten(label, 45)
            ));
        }
        if let Some(title) = trimmed("publish_page_title") {
            return Some(format!(
                "🚀 Antigravity building “{}”…",
                crate::util::shorten(title, 45)
            ));
        }
        if let Some(task) = trimmed("task") {
            let one_line = task.split_whitespace().collect::<Vec<_>>().join(" ");
            return Some(format!(
                "🚀 Antigravity: “{}”…",
                crate::util::shorten(&one_line, 45)
            ));
        }
        self.tool_status(tool, args).map(str::to_string)
    }

    fn tool_concurrency(&self, _tool: &str, _args: &Value) -> ToolConcurrency {
        ToolConcurrency::Mutating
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

        let (mut staged_inputs, mut stage_warnings) =
            if include_attachments || !message_ids.is_empty() {
                let staged = stage_discord_attachments(
                    &ctx.http,
                    asker.channel,
                    asker.message,
                    include_attachments,
                    &message_ids,
                    StageAttachmentLimits {
                        max_files: MAX_STAGED_ATTACHMENTS,
                        max_file_bytes: MAX_ATTACHMENT_BYTES,
                        max_total_bytes: MAX_TOTAL_DOWNLOAD_BYTES,
                    },
                )
                .await
                .map_err(|err| user_error(err.to_string()))?;
                let inputs = staged
                    .files
                    .into_iter()
                    .map(|f| StagedInput {
                        name: f.name,
                        data: f.data,
                    })
                    .collect();
                (inputs, staged.warnings)
            } else {
                (Vec::new(), Vec::new())
            };

        let workspace_files: Vec<String> = args
            .get("workspace_files")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !workspace_files.is_empty() {
            let sandbox = SandboxClient::from_bot_config(&ctx.config);
            if !sandbox.is_configured_and_present() {
                return Err(user_error(
                    "couldn't stage `workspace_files` because `vivy-sandboxd` is not running on this host.",
                ));
            }
            let ws_id = workspace_id_for(asker.guild.map(|g| g.get()), asker.user.get());
            let mut used_names: std::collections::HashSet<String> = staged_inputs
                .iter()
                .map(|i| i.name.to_ascii_lowercase())
                .collect();
            let mut total_bytes: usize = staged_inputs.iter().map(|i| i.data.len()).sum();
            for raw in workspace_files {
                if staged_inputs.len() >= MAX_STAGED_ATTACHMENTS {
                    stage_warnings.push(format!(
                        "skipped workspace file `{raw}` (max {MAX_STAGED_ATTACHMENTS} staged inputs)"
                    ));
                    break;
                }
                let remaining = MAX_TOTAL_DOWNLOAD_BYTES.saturating_sub(total_bytes);
                if remaining == 0 {
                    stage_warnings.push(format!(
                        "skipped workspace file `{raw}` (total staged input limit {} MiB reached)",
                        MAX_TOTAL_DOWNLOAD_BYTES / (1024 * 1024)
                    ));
                    break;
                }
                let trimmed = raw
                    .strip_prefix("/workspace/")
                    .or_else(|| raw.strip_prefix("workspace/"))
                    .unwrap_or(&raw);
                let clean = sanitize_rel_path(trimmed)
                    .map_err(|err| user_error(format!("invalid workspace file `{raw}`: {err}")))?;
                let rel = clean.to_string_lossy().into_owned();
                let max_read = remaining.min(MAX_ATTACHMENT_BYTES) as u64;
                let data = sandbox
                    .read_workspace_bytes(&ws_id, &rel, max_read)
                    .await
                    .map_err(|err| {
                        user_error(format!("couldn't read `/workspace/{rel}`: {err:#}"))
                    })?;
                total_bytes = total_bytes.saturating_add(data.len());
                let base_name = clean
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(rel);
                let name = crate::util::media::unique_staged_name(
                    &base_name,
                    staged_inputs.len() + 1,
                    &mut used_names,
                );
                staged_inputs.push(StagedInput { name, data });
            }
        }

        let expect_page = publish_page_title.is_some() || update_page_id.is_some();
        let req = AgyRunRequest {
            prompt: task,
            model: settings.model.clone(),
            effort,
            resume_conversation_id,
            timeout_secs,
            inputs: Vec::new(),
            expect_page,
            request_id: None,
        };

        let client = settings.client();
        let result = client.run(req, &staged_inputs).await.map_err(|err| {
            user_error(format!("Antigravity worker unavailable or failed: {err:#}"))
        })?;

        let save_outputs_dir = match args
            .get("save_outputs_to_workspace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                if !ctx
                    .allows_async("sandbox", asker.guild, asker.channel)
                    .await
                {
                    return Err(user_error(
                        "saving outputs to `/workspace` isn't allowed here because the sandbox feature is disabled in this channel.",
                    ));
                }
                Some(
                    crate::util::sandbox::sanitize_rel_path(raw)
                        .map_err(|err| {
                            user_error(format!("invalid `save_outputs_to_workspace`: {err}"))
                        })?
                        .to_string_lossy()
                        .into_owned(),
                )
            }
            None => None,
        };
        let publish_page_slug = args
            .get("publish_page_slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let meta = &result.meta;
        let upload_limit = ctx.upload_limit(asker.guild);
        let mut reply_files = Vec::new();
        let mut attached_names = Vec::new();
        let mut skipped_files = Vec::new();
        let mut saved_ws_files = Vec::new();
        let mut images = Vec::new();

        let ws_client = save_outputs_dir
            .as_ref()
            .map(|_| crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config));
        let ws_id =
            crate::util::sandbox::workspace_id_for(asker.guild.map(|g| g.get()), asker.user.get());

        for file in result.output_files {
            if let (Some(dir), Some(client)) = (&save_outputs_dir, &ws_client) {
                let filename = Path::new(&file.path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&file.path);
                let dest = format!("{dir}/{filename}");
                if let Ok(clean_pb) = crate::util::sandbox::sanitize_rel_path(&dest) {
                    let clean_dest = clean_pb.to_string_lossy().into_owned();
                    match client
                        .write_workspace_file(&ws_id, &clean_dest, &file.data)
                        .await
                    {
                        Ok(_) => saved_ws_files.push(format!("/workspace/{clean_dest}")),
                        Err(err) => warn!(
                            path = %clean_dest,
                            "couldn't save antigravity output to workspace: {err:#}"
                        ),
                    }
                }
            }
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
                images.push(ModelImage::new(mime, file.data.clone()));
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
            let store = PageStore::from_config(&ctx.config);
            let caller = PageCaller::new(
                asker.guild.map(|g| g.get()),
                asker.user.get(),
                ctx.can_admin(asker.user),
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
                        page_notice =
                            Some(pages::format_publish_summary("Updated in-place", &pm, &url));
                    }
                    Err(err) => {
                        warn!("failed updating page from antigravity_task: {err:#}");
                        page_notice = Some(format!("Page update failed: {err:#}"));
                    }
                }
            } else if let Some(title) = publish_page_title {
                let pinned = pin_page.unwrap_or(false);
                let store_c = store.clone();
                let slug = publish_page_slug.clone();
                let published = tokio::task::spawn_blocking(move || {
                    store_c.publish(&title, slug.as_deref(), &caller, pinned, files)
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
                        page_notice = Some(pages::format_publish_summary("Published", &pm, &url));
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
        if !stage_warnings.is_empty() {
            summary.push_str(&format!(
                "\nAttachment warnings:\n- {}",
                stage_warnings.join("\n- ")
            ));
        }
        if !attached_names.is_empty() {
            summary.push_str(&format!(
                "\nAttached to Discord reply: {}",
                attached_names.join(", ")
            ));
        }
        if !saved_ws_files.is_empty() {
            summary.push_str(&format!(
                "\nSaved to sandbox `/workspace`: {}",
                saved_ws_files.join(", ")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_defaults_and_custom_toml() {
        let def: Settings = toml::from_str("enabled = true").unwrap();
        assert_eq!(def.owner_id, None);
        assert_eq!(def.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(def.pages_base_url, None);

        let custom: Settings = toml::from_str(
            r#"
            owner_id = 123456789012345678
            timeout_secs = 420
            effort = "high"
            model = "gemini-4-neon"
            pages_dir = "/var/www/legacy"
            pages_base_url = "https://pages.kirei.moe"
            page_ttl_days = 14
            max_page_bytes = 1048576
            "#,
        )
        .unwrap();
        assert_eq!(custom.owner_id, Some(123456789012345678));
        assert_eq!(custom.timeout_secs, 420);
        assert_eq!(custom.effort.as_deref(), Some("high"));
        assert_eq!(custom.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(custom.pages_dir.as_deref(), Some("/var/www/legacy"));
    }

    #[test]
    fn dynamic_tool_status_formats_page_builds_updates_and_task_previews() {
        assert_eq!(
            Antigravity.dynamic_tool_status(
                TOOL_TASK,
                &json!({"task": "rebuild", "update_page_id": "movies-1234"})
            ),
            Some("🚀 Antigravity updating “movies-1234”…".to_string())
        );
        assert_eq!(
            Antigravity.dynamic_tool_status(
                TOOL_TASK,
                &json!({"task": "build dashboard", "publish_page_title": "Movie Ratings"})
            ),
            Some("🚀 Antigravity building “Movie Ratings”…".to_string())
        );
        assert_eq!(
            Antigravity.dynamic_tool_status(
                TOOL_TASK,
                &json!({"task": "Analyze\n  the   spreadsheet   totals"})
            ),
            Some("🚀 Antigravity: “Analyze the spreadsheet totals”…".to_string())
        );
        assert_eq!(
            Antigravity.dynamic_tool_status(TOOL_TASK, &json!({})),
            Some("🚀 Delegating to Antigravity worker…".to_string())
        );
        assert_eq!(Antigravity.dynamic_tool_status("other", &json!({})), None);
    }
}
