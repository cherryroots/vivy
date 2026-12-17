//! Admin & owner Components V2 browser for the persistent sandbox `/workspace` directory.
//!
//! Exposed inside `/dashboard` (`📁 Workspace`) exclusively to bot admins and the bot owner
//! (`ctx.is_admin(user) || ctx.is_owner(user)`). Supports browsing folders, opening/previewing
//! text and code files inline, downloading/opening any file ephemerally (images, audio, video,
//! documents, archives), and deleting files or folders with inline 2-step confirmation.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use tracing::{info, warn};
use twilight_model::channel::message::component::{ButtonStyle, Component};

use super::Settings;
use crate::core::interaction::{ComponentInteraction, Respond as _};
use crate::core::{BotCtx, DashboardCtx, DashboardGroup, DashboardTab, Result, user_error};
use crate::util::discord::{
    Draft, GuildId, UserId, button, buttons, dashboard_back_button, emoji, menu, menu_option,
    menu_row, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::pages::format_bytes;
use crate::util::sandbox::{
    SandboxClient, WorkspaceAction, WorkspaceEntry, WorkspaceRequest, WorkspaceResponse,
    sanitize_rel_path, workspace_id_for,
};
use crate::util::{count, shorten};

const ACCENT_WORKSPACE: u32 = crate::util::discord::VIVY_TEAL;
const ACCENT_DANGER: u32 = 0xED4245;

/// Direct children shown per directory page (must stay <= 25 for Discord select menus).
const ITEMS_PER_PAGE: usize = 10;
/// Characters shown per page in inline UTF-8 file previews.
const PREVIEW_CHUNK_CHARS: usize = 1800;
/// Maximum bytes read from `vivy-sandboxd` for an inline UTF-8 text preview.
const PREVIEW_READ_BYTES: usize = 64 * 1024;
/// Maximum inline path length embedded directly in a `custom_id` before falling back to a token.
const MAX_INLINE_REF_BYTES: usize = 48;

static PATH_TOKENS: LazyLock<Mutex<HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Whether `user` is allowed to see and use the Workspace browser (bot admins + bot owner).
pub fn is_authorized(ctx: &BotCtx, user: UserId) -> bool {
    ctx.can_admin(user)
}

/// Tab descriptor for the `/workspace` browser in `/dashboard`.
pub fn workspace_tab() -> DashboardTab {
    DashboardTab {
        key: "workspace",
        emoji: "📁",
        label: "Workspace",
        order: 80,
        group: DashboardGroup::Admin,
    }
}

fn client_from_ctx(ctx: &BotCtx) -> SandboxClient {
    ctx.config
        .feature::<Settings>("sandbox")
        .map(|s| s.client())
        .unwrap_or_else(|_| SandboxClient::from_config(None))
}

fn workspace_id(guild: Option<GuildId>, user: UserId) -> String {
    workspace_id_for(guild.map(|g| g.get()), user.get())
}

/// Encodes a clean relative workspace path (`""` for root) into a compact ref safe for
/// `:`-delimited `custom_id`s and Discord's 100-char limit.
fn encode_ref(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    if path.len() <= MAX_INLINE_REF_BYTES && !path.contains(':') && !path.starts_with('@') {
        return path.to_string();
    }
    let mut map = PATH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((&existing_id, _)) = map.iter().find(|(_, p)| p.as_str() == path) {
        return format!("@{existing_id}");
    }
    let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    if map.len() > 512 {
        let cutoff = id.saturating_sub(256);
        map.retain(|&k, _| k >= cutoff);
    }
    map.insert(id, path.to_string());
    format!("@{id}")
}

/// Decodes a path ref back into a validated clean relative path (`""` for root).
fn decode_ref(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return Some(String::new());
    }
    let candidate = if let Some(id_str) = raw.strip_prefix('@') {
        let id: u64 = id_str.parse().ok()?;
        let map = PATH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id)?.clone()
    } else {
        raw.to_string()
    };
    let clean = sanitize_rel_path(&candidate).ok()?;
    Some(clean.to_string_lossy().into_owned())
}

fn parent_dir(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

fn file_name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn display_path(rel: &str, is_dir: bool) -> String {
    if rel.is_empty() {
        "/workspace".to_string()
    } else if is_dir {
        format!("/workspace/{rel}/")
    } else {
        format!("/workspace/{rel}")
    }
}

/// Returns a one-line summary for `/dashboard`'s overview card.
/// Never fails the overview if `vivy-sandboxd` is offline or unreachable.
pub async fn dashboard_summary(ctx: &BotCtx, req: &DashboardCtx) -> String {
    let client = client_from_ctx(ctx);
    let ws_id = workspace_id(req.guild, req.user);
    let list_req = WorkspaceRequest {
        workspace_id: ws_id,
        action: WorkspaceAction::List { path: None },
        request_id: None,
    };
    match tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        client.workspace(list_req),
    )
    .await
    {
        Ok(Ok(resp)) => {
            let file_count = resp.entries.iter().filter(|e| !e.is_dir).count();
            let used = format_bytes(resp.used_bytes);
            let quota = format_bytes(resp.quota_bytes);
            if file_count == 0 && resp.entries.is_empty() {
                format!("Empty · 0 B / {quota}")
            } else if resp.truncated {
                format!("{used} / {quota} · {file_count}+ files")
            } else {
                format!("{used} / {quota} · {}", count(file_count, "file"))
            }
        }
        Ok(Err(err)) if format!("{err:#}").contains("busy") => "Busy (sandbox running)".to_string(),
        Err(_) => "Busy (sandbox running)".to_string(),
        Ok(Err(_)) => "Sandbox offline".to_string(),
    }
}

/// Renders the root `/workspace` directory tab when opened from `/dashboard`.
pub async fn render_dashboard_tab(ctx: &BotCtx, req: &DashboardCtx) -> Result<Draft> {
    if !is_authorized(ctx, req.user) {
        return Err(user_error(
            "Only bot admins and the bot owner can browse the persistent workspace.",
        ));
    }
    let client = client_from_ctx(ctx);
    let ws_id = workspace_id(req.guild, req.user);
    let is_guild = req.guild.is_some();
    Ok(load_and_render_dir(&client, &ws_id, is_guild, "", 0, None).await)
}

#[derive(Debug, PartialEq, Eq)]
enum WsAction {
    /// Open or paginate a directory view (`dir`, `page`).
    Dir { dir: String, page: usize },
    /// Select an entry from the current page's select menu (`dir`, `page`).
    Select { dir: String, page: usize },
    /// Open or paginate a file detail / preview view (`path`, `page`).
    File { path: String, page: usize },
    /// Download/open a file as an ephemeral Discord attachment (`path`).
    Download { path: String },
    /// Share a workspace file publicly into the current Discord channel (`path`).
    Share { path: String },
    /// Prompt 2-step delete confirmation for a file or folder.
    DeleteAsk { is_dir: bool, path: String },
    /// Execute confirmed deletion of a file or folder.
    DeleteConfirm { is_dir: bool, path: String },
    /// Cancel deletion and return to the item view.
    DeleteCancel { is_dir: bool, path: String },
}

fn parse_ws_action(action: &str) -> Option<WsAction> {
    let rest = action.strip_prefix("ws:")?;
    if rest == "root" {
        return Some(WsAction::Dir {
            dir: String::new(),
            page: 0,
        });
    }
    if let Some(dir_ref) = rest.strip_prefix("up:") {
        let dir = decode_ref(dir_ref)?;
        return Some(WsAction::Dir { dir, page: 0 });
    }
    if let Some(file_ref) = rest.strip_prefix("dl:") {
        let path = decode_ref(file_ref)?;
        if path.is_empty() {
            return None;
        }
        return Some(WsAction::Download { path });
    }
    if let Some(file_ref) = rest.strip_prefix("share:") {
        let path = decode_ref(file_ref)?;
        if path.is_empty() {
            return None;
        }
        return Some(WsAction::Share { path });
    }

    let (op, tail) = rest.split_once(':')?;
    match op {
        "prev" | "next" | "refresh" | "dir" => {
            let (page_str, dir_ref) = tail.split_once(':')?;
            let page = page_str.parse().ok()?;
            let dir = decode_ref(dir_ref)?;
            Some(WsAction::Dir { dir, page })
        }
        "sel" => {
            let (page_str, dir_ref) = tail.split_once(':')?;
            let page = page_str.parse().ok()?;
            let dir = decode_ref(dir_ref)?;
            Some(WsAction::Select { dir, page })
        }
        "fprev" | "fnext" | "frefresh" | "file" => {
            let (page_str, file_ref) = tail.split_once(':')?;
            let page = page_str.parse().ok()?;
            let path = decode_ref(file_ref)?;
            if path.is_empty() {
                return None;
            }
            Some(WsAction::File { path, page })
        }
        "del_ask" | "del_yes" | "del_no" => {
            let (kind, target_ref) = tail.split_once(':')?;
            let is_dir = match kind {
                "d" => true,
                "f" => false,
                _ => return None,
            };
            let path = decode_ref(target_ref)?;
            if path.is_empty() {
                return None;
            }
            Some(match op {
                "del_ask" => WsAction::DeleteAsk { is_dir, path },
                "del_yes" => WsAction::DeleteConfirm { is_dir, path },
                _ => WsAction::DeleteCancel { is_dir, path },
            })
        }
        _ => None,
    }
}

/// Handles every `sandbox:ws:*` button and select menu interaction.
pub async fn handle_component(ctx: &BotCtx, i: &ComponentInteraction, action: &str) -> Result<()> {
    if !is_authorized(ctx, i.user.id) {
        return Err(user_error(
            "Only bot admins and the bot owner can use the workspace browser.",
        ));
    }

    let Some(parsed) = parse_ws_action(action) else {
        return Err(user_error(
            "That Workspace button expired. Reopen Workspace from `/dashboard`.",
        ));
    };

    let client = client_from_ctx(ctx);
    let ws_id = workspace_id(i.guild_id, i.user.id);
    let is_guild = i.guild_id.is_some();
    let upload_limit = ctx.upload_limit(i.guild_id) as u64;

    if let WsAction::Download { path } = parsed {
        return handle_download(ctx, i, &client, &ws_id, &path, upload_limit).await;
    }
    if let WsAction::Share { path } = parsed {
        return handle_share(ctx, i, &client, &ws_id, &path, upload_limit).await;
    }

    // Acknowledge the component update first so slow disk/lock waits never trip Discord's 3s cap.
    i.defer(ctx).await?;

    let draft = match parsed {
        WsAction::Dir { dir, page } => {
            load_and_render_dir(&client, &ws_id, is_guild, &dir, page, None).await
        }
        WsAction::Select { dir, page } => {
            let Some(val) = i.values.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                let d = load_and_render_dir(
                    &client,
                    &ws_id,
                    is_guild,
                    &dir,
                    page,
                    Some("⚠️ Pick a folder or file from the menu."),
                )
                .await;
                i.edit_response(ctx, d).await?;
                return Ok(());
            };
            let Some((kind, target_ref)) = val.split_once(':') else {
                let d = load_and_render_dir(
                    &client,
                    &ws_id,
                    is_guild,
                    &dir,
                    page,
                    Some("⚠️ That entry reference is invalid."),
                )
                .await;
                i.edit_response(ctx, d).await?;
                return Ok(());
            };
            match decode_ref(target_ref) {
                Some(target) if kind == "d" => {
                    load_and_render_dir(&client, &ws_id, is_guild, &target, 0, None).await
                }
                Some(target) if kind == "f" && !target.is_empty() => {
                    load_and_render_file(&client, &ws_id, is_guild, &target, 0, upload_limit, None)
                        .await
                }
                _ => {
                    load_and_render_dir(
                        &client,
                        &ws_id,
                        is_guild,
                        &dir,
                        page,
                        Some("⚠️ That menu item expired — refreshed list."),
                    )
                    .await
                }
            }
        }
        WsAction::File { path, page } => {
            load_and_render_file(&client, &ws_id, is_guild, &path, page, upload_limit, None).await
        }
        WsAction::DeleteAsk { is_dir, path } => {
            load_and_render_delete_confirm(&client, &ws_id, is_guild, is_dir, &path).await
        }
        WsAction::DeleteConfirm { is_dir, path } => {
            let del_req = WorkspaceRequest {
                workspace_id: ws_id.clone(),
                action: WorkspaceAction::Delete { path: path.clone() },
                request_id: None,
            };
            let parent = parent_dir(&path);
            match client.workspace(del_req).await {
                Ok(_) => {
                    info!(
                        user = i.user.id.get(),
                        guild = i.guild_id.map(|g| g.get()),
                        workspace = %ws_id,
                        path = %path,
                        is_dir,
                        "deleted workspace entry via dashboard"
                    );
                    let shown = display_path(&path, is_dir);
                    let notice = format!("🗑️ Deleted `{shown}`.");
                    load_and_render_dir(&client, &ws_id, is_guild, &parent, 0, Some(&notice)).await
                }
                Err(err) => {
                    warn!(workspace = %ws_id, path = %path, "workspace delete failed: {err:#}");
                    let notice = shorten(&format!("⚠️ Could not delete: {err:#}"), 240);
                    if is_dir {
                        load_and_render_dir(&client, &ws_id, is_guild, &path, 0, Some(&notice))
                            .await
                    } else {
                        load_and_render_file(
                            &client,
                            &ws_id,
                            is_guild,
                            &path,
                            0,
                            upload_limit,
                            Some(&notice),
                        )
                        .await
                    }
                }
            }
        }
        WsAction::DeleteCancel { is_dir, path } => {
            if is_dir {
                load_and_render_dir(&client, &ws_id, is_guild, &path, 0, None).await
            } else {
                load_and_render_file(&client, &ws_id, is_guild, &path, 0, upload_limit, None).await
            }
        }
        WsAction::Download { .. } | WsAction::Share { .. } => unreachable!("handled above"),
    };

    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn handle_download(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    client: &SandboxClient,
    ws_id: &str,
    path: &str,
    upload_limit: u64,
) -> Result<()> {
    i.defer_ephemeral(ctx).await?;

    let bytes = match client.read_workspace_bytes(ws_id, path, upload_limit).await {
        Ok(data) => data,
        Err(err) => {
            let draft = Draft::new()
                .content(shorten(
                    &format!(
                        "⚠️ Could not download `{}`: {err:#}",
                        display_path(path, false)
                    ),
                    1950,
                ))
                .allowed_mentions(no_pings())
                .ephemeral();
            i.edit_response(ctx, draft).await?;
            return Ok(());
        }
    };

    if bytes.is_empty() {
        let draft = Draft::new()
            .content(format!(
                "📄 `{}` is empty (0 B), so there's nothing to attach.",
                display_path(path, false)
            ))
            .allowed_mentions(no_pings())
            .ephemeral();
        i.edit_response(ctx, draft).await?;
        return Ok(());
    }

    let size_label = format_bytes(bytes.len() as u64);
    let fname = file_name_of(path).to_string();
    let draft = Draft::new()
        .content(format!(
            "📎 **`{}`** ({size_label})",
            display_path(path, false)
        ))
        .file(fname, bytes)
        .allowed_mentions(no_pings())
        .ephemeral();
    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn handle_share(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    client: &SandboxClient,
    ws_id: &str,
    path: &str,
    upload_limit: u64,
) -> Result<()> {
    i.defer_ephemeral(ctx).await?;
    let bytes = match client.read_workspace_bytes(ws_id, path, upload_limit).await {
        Ok(data) => data,
        Err(err) => {
            let draft = Draft::new()
                .content(shorten(
                    &format!(
                        "⚠️ Could not share `{}`: {err:#}",
                        display_path(path, false)
                    ),
                    1950,
                ))
                .allowed_mentions(no_pings())
                .ephemeral();
            i.edit_response(ctx, draft).await?;
            return Ok(());
        }
    };
    if bytes.is_empty() {
        let draft = Draft::new()
            .content(format!(
                "📄 `{}` is empty (0 B), so there's nothing to share.",
                display_path(path, false)
            ))
            .allowed_mentions(no_pings())
            .ephemeral();
        i.edit_response(ctx, draft).await?;
        return Ok(());
    }
    let fname = file_name_of(path).to_string();
    let caption = format!(
        "-# Shared from `{}` by <@{}>",
        display_path(path, false),
        i.user.id
    );
    match Draft::new()
        .content(caption)
        .file(fname, bytes)
        .allowed_mentions(no_pings())
        .send(&ctx.http, i.channel_id)
        .await
    {
        Ok(_) => {
            i.edit_response(
                ctx,
                Draft::new()
                    .content(format!(
                        "✅ Shared `{}` to this channel.",
                        display_path(path, false)
                    ))
                    .allowed_mentions(no_pings())
                    .ephemeral(),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                Draft::new()
                    .content(shorten(
                        &format!("⚠️ Couldn't share to channel: {err:#}"),
                        1950,
                    ))
                    .allowed_mentions(no_pings())
                    .ephemeral(),
            )
            .await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Data shaping: direct children + folder rollup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirItem {
    is_dir: bool,
    name: String,
    rel_path: String,
    size: u64,
    file_count: usize,
    modified_at: i64,
}

/// Extracts direct children of `dir` (`""` for workspace root) from `vivy-sandboxd`'s recursive
/// `WorkspaceEntry` listing, rolling up descendant file counts & sizes for each direct subfolder.
fn direct_children(dir: &str, entries: &[WorkspaceEntry]) -> Vec<DirItem> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };

    let mut folders: BTreeMap<String, DirItem> = BTreeMap::new();
    let mut files: BTreeMap<String, DirItem> = BTreeMap::new();

    for entry in entries {
        let trimmed = entry.path.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == dir {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix(&prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        if let Some((child_dir, _)) = rest.split_once('/') {
            let child_rel = if prefix.is_empty() {
                child_dir.to_string()
            } else {
                format!("{prefix}{child_dir}")
            };
            let item = folders
                .entry(child_dir.to_string())
                .or_insert_with(|| DirItem {
                    is_dir: true,
                    name: child_dir.to_string(),
                    rel_path: child_rel,
                    size: 0,
                    file_count: 0,
                    modified_at: entry.modified_at,
                });
            if !entry.is_dir {
                item.file_count += 1;
                item.size = item.size.saturating_add(entry.size);
            }
            item.modified_at = item.modified_at.max(entry.modified_at);
        } else if entry.is_dir {
            let child_rel = trimmed.to_string();
            folders
                .entry(rest.to_string())
                .and_modify(|item| item.modified_at = item.modified_at.max(entry.modified_at))
                .or_insert_with(|| DirItem {
                    is_dir: true,
                    name: rest.to_string(),
                    rel_path: child_rel,
                    size: 0,
                    file_count: 0,
                    modified_at: entry.modified_at,
                });
        } else {
            files.insert(
                rest.to_string(),
                DirItem {
                    is_dir: false,
                    name: rest.to_string(),
                    rel_path: trimmed.to_string(),
                    size: entry.size,
                    file_count: 0,
                    modified_at: entry.modified_at,
                },
            );
        }
    }

    let mut out = Vec::with_capacity(folders.len() + files.len());
    out.extend(folders.into_values());
    out.extend(files.into_values());
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Text { lang: &'static str },
    Image,
    Audio,
    Video,
    Pdf,
    Archive,
    Binary,
}

impl FileKind {
    fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "avif" | "ico") => Self::Image,
            Some("mp3" | "wav" | "ogg" | "opus" | "flac" | "m4a" | "aac" | "mid" | "midi") => {
                Self::Audio
            }
            Some("mp4" | "webm" | "mov" | "mkv" | "avi") => Self::Video,
            Some("pdf") => Self::Pdf,
            Some("zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar") => Self::Archive,
            Some(
                "xlsx" | "xls" | "docx" | "doc" | "pptx" | "ppt" | "sqlite" | "sqlite3" | "db"
                | "parquet" | "pkl" | "pickle" | "npy" | "npz" | "onnx" | "wasm" | "bin" | "exe"
                | "so" | "dylib" | "dll" | "ttf" | "otf" | "woff" | "woff2" | "sf2",
            ) => Self::Binary,
            Some("py") => Self::Text { lang: "python" },
            Some("rs") => Self::Text { lang: "rust" },
            Some("js" | "mjs" | "cjs") => Self::Text { lang: "js" },
            Some("ts" | "mts" | "cts") => Self::Text { lang: "ts" },
            Some("json") => Self::Text { lang: "json" },
            Some("toml") => Self::Text { lang: "toml" },
            Some("yaml" | "yml") => Self::Text { lang: "yaml" },
            Some("html" | "htm") => Self::Text { lang: "html" },
            Some("css") => Self::Text { lang: "css" },
            Some("xml" | "svg") => Self::Text { lang: "xml" },
            Some("sh" | "bash" | "zsh") => Self::Text { lang: "bash" },
            Some("sql") => Self::Text { lang: "sql" },
            Some("md" | "markdown") => Self::Text { lang: "markdown" },
            Some("csv" | "tsv" | "txt" | "log" | "ini" | "cfg" | "conf" | "env" | "typ") => {
                Self::Text { lang: "" }
            }
            Some("c" | "h") => Self::Text { lang: "c" },
            Some("cpp" | "cc" | "hpp") => Self::Text { lang: "cpp" },
            Some("go") => Self::Text { lang: "go" },
            Some("java") => Self::Text { lang: "java" },
            Some("rb") => Self::Text { lang: "ruby" },
            Some("lua") => Self::Text { lang: "lua" },
            // Unknown or missing extension: try UTF-8 read and fall back cleanly if binary.
            _ => Self::Text { lang: "" },
        }
    }

    fn emoji(self) -> &'static str {
        match self {
            Self::Text { lang } => match lang {
                "python" | "rust" | "js" | "ts" | "bash" | "c" | "cpp" | "go" | "java" | "ruby"
                | "lua" | "html" | "css" | "sql" => "📜",
                "json" | "toml" | "yaml" | "xml" => "📊",
                "markdown" => "📝",
                _ => "📄",
            },
            Self::Image => "🖼️",
            Self::Audio => "🎵",
            Self::Video => "🎬",
            Self::Pdf => "📕",
            Self::Archive => "📦",
            Self::Binary => "📦",
        }
    }

    fn is_inline_discord_media(self) -> bool {
        matches!(self, Self::Image | Self::Audio | Self::Video)
    }

    fn should_try_text_preview(self) -> bool {
        matches!(self, Self::Text { .. })
    }

    fn label(self, path: &str) -> String {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_uppercase());
        match (self, ext) {
            (Self::Image, Some(e)) => format!("Image ({e})"),
            (Self::Audio, Some(e)) => format!("Audio ({e})"),
            (Self::Video, Some(e)) => format!("Video ({e})"),
            (Self::Pdf, _) => "PDF document".to_string(),
            (Self::Archive, Some(e)) => format!("Archive ({e})"),
            (Self::Binary, Some(e)) => format!("Binary file ({e})"),
            (Self::Text { .. }, Some(e)) => format!("Text / {e}"),
            _ => "File".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Load + render views
// ---------------------------------------------------------------------------

async fn load_and_render_dir(
    client: &SandboxClient,
    ws_id: &str,
    is_guild: bool,
    dir: &str,
    page: usize,
    notice: Option<&str>,
) -> Draft {
    let list_req = WorkspaceRequest {
        workspace_id: ws_id.to_string(),
        action: WorkspaceAction::List {
            path: (!dir.is_empty()).then(|| dir.to_string()),
        },
        request_id: None,
    };
    match client.workspace(list_req).await {
        Ok(resp) => render_dir_view(is_guild, dir, &resp, page, notice),
        Err(err) => {
            // If a subfolder was just deleted or moved, fall back gracefully to root.
            if !dir.is_empty() {
                let root_req = WorkspaceRequest {
                    workspace_id: ws_id.to_string(),
                    action: WorkspaceAction::List { path: None },
                    request_id: None,
                };
                if let Ok(root_resp) = client.workspace(root_req).await {
                    let msg = format!(
                        "⚠️ `{}` is no longer available — returned to `/workspace`.",
                        display_path(dir, true)
                    );
                    return render_dir_view(is_guild, "", &root_resp, 0, Some(&msg));
                }
            }
            render_unavailable_view(is_guild, &format!("{err:#}"))
        }
    }
}

async fn load_and_render_file(
    client: &SandboxClient,
    ws_id: &str,
    is_guild: bool,
    path: &str,
    page: usize,
    upload_limit: u64,
    notice: Option<&str>,
) -> Draft {
    let parent = parent_dir(path);
    let stat_req = WorkspaceRequest {
        workspace_id: ws_id.to_string(),
        action: WorkspaceAction::Stat {
            path: path.to_string(),
        },
        request_id: None,
    };
    let stat_resp = match client.workspace(stat_req).await {
        Ok(r) => r,
        Err(err) => return render_unavailable_view(is_guild, &format!("{err:#}")),
    };

    let Some(entry) = stat_resp
        .entries
        .iter()
        .find(|e| !e.is_dir && e.path == path)
        .cloned()
    else {
        let msg = format!("⚠️ `{}` no longer exists.", display_path(path, false));
        return load_and_render_dir(client, ws_id, is_guild, &parent, 0, Some(&msg)).await;
    };

    let kind = FileKind::from_path(path);
    let preview = if kind.should_try_text_preview() && entry.size > 0 {
        let read_req = WorkspaceRequest {
            workspace_id: ws_id.to_string(),
            action: WorkspaceAction::Read {
                path: path.to_string(),
                max_bytes: Some(PREVIEW_READ_BYTES),
            },
            request_id: None,
        };
        match client.workspace(read_req).await {
            Ok(resp) => resp.content.map(|text| TextPreview {
                text,
                truncated: resp.truncated,
            }),
            Err(_) => None,
        }
    } else {
        None
    };

    render_file_view(
        is_guild,
        &entry,
        stat_resp.used_bytes,
        stat_resp.quota_bytes,
        preview.as_ref(),
        page,
        upload_limit,
        notice,
    )
}

async fn load_and_render_delete_confirm(
    client: &SandboxClient,
    ws_id: &str,
    is_guild: bool,
    is_dir: bool,
    path: &str,
) -> Draft {
    let summary = if is_dir {
        let list_req = WorkspaceRequest {
            workspace_id: ws_id.to_string(),
            action: WorkspaceAction::List {
                path: Some(path.to_string()),
            },
            request_id: None,
        };
        match client.workspace(list_req).await {
            Ok(resp) => {
                let files = resp.entries.iter().filter(|e| !e.is_dir).count();
                let bytes: u64 = resp
                    .entries
                    .iter()
                    .filter(|e| !e.is_dir)
                    .map(|e| e.size)
                    .sum();
                if files == 0 {
                    "Empty folder".to_string()
                } else {
                    let plus = if resp.truncated { "+" } else { "" };
                    format!("{files}{plus} file(s) · {}", format_bytes(bytes))
                }
            }
            Err(err) => return render_unavailable_view(is_guild, &format!("{err:#}")),
        }
    } else {
        let stat_req = WorkspaceRequest {
            workspace_id: ws_id.to_string(),
            action: WorkspaceAction::Stat {
                path: path.to_string(),
            },
            request_id: None,
        };
        match client.workspace(stat_req).await {
            Ok(resp) => {
                if let Some(entry) = resp.entries.iter().find(|e| !e.is_dir && e.path == path) {
                    format_bytes(entry.size)
                } else {
                    let parent = parent_dir(path);
                    let msg = format!("⚠️ `{}` no longer exists.", display_path(path, false));
                    return load_and_render_dir(client, ws_id, is_guild, &parent, 0, Some(&msg))
                        .await;
                }
            }
            Err(err) => return render_unavailable_view(is_guild, &format!("{err:#}")),
        }
    };

    render_delete_confirm_view(is_dir, path, &summary)
}

#[derive(Debug, Clone)]
struct TextPreview {
    text: String,
    truncated: bool,
}

fn scope_title(is_guild: bool) -> &'static str {
    if is_guild {
        "Server Workspace"
    } else {
        "DM Workspace"
    }
}

fn usage_line(used: u64, quota: u64) -> String {
    let pct = if quota > 0 {
        (used as f64 / quota as f64) * 100.0
    } else {
        0.0
    };
    format!(
        "{} / {} ({pct:.1}%)",
        format_bytes(used),
        format_bytes(quota)
    )
}

fn render_unavailable_view(is_guild: bool, detail: &str) -> Draft {
    let title = scope_title(is_guild);
    let body = format!(
        "### 📁 {title}\n⚠️ Could not reach the sandbox workspace daemon right now.\n-# {}",
        shorten(detail, 240)
    );
    let nav = vec![
        button("sandbox:ws:root", "Retry", ButtonStyle::Secondary).emoji(emoji("🔄")),
        dashboard_back_button(),
    ];
    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT_WORKSPACE),
            vec![v2_text(body), v2_separator(), buttons(nav)],
        )])
}

fn render_dir_view(
    is_guild: bool,
    dir: &str,
    resp: &WorkspaceResponse,
    requested_page: usize,
    notice: Option<&str>,
) -> Draft {
    let title = scope_title(is_guild);
    let items = direct_children(dir, &resp.entries);
    let folder_count = items.iter().filter(|i| i.is_dir).count();
    let file_count = items.len() - folder_count;

    let mut header = vec![
        format!("### 📁 {title}"),
        format!("`{}`", display_path(dir, true)),
        format!(
            "-# {} · {}, {}{}",
            usage_line(resp.used_bytes, resp.quota_bytes),
            count(folder_count, "folder"),
            count(file_count, "file"),
            if resp.truncated {
                " · listing capped at 500 entries"
            } else {
                ""
            }
        ),
    ];
    if let Some(n) = notice {
        header.push(String::new());
        header.push(shorten(n, 240));
    }

    let dir_ref = encode_ref(dir);
    let mut children: Vec<Component> = Vec::new();

    if items.is_empty() {
        header.push(String::new());
        header.push(if dir.is_empty() {
            "This workspace is empty. Files saved to `/workspace` during sandbox runs, music/voice saves, or routines will appear here.".to_string()
        } else {
            "This folder is empty.".to_string()
        });
        children.push(v2_text(header.join("\n")));
        children.push(v2_separator());
        append_dir_buttons(&mut children, dir, &dir_ref, 0, 1);
    } else {
        let total_pages = items.len().div_ceil(ITEMS_PER_PAGE).max(1);
        let page = requested_page.min(total_pages - 1);
        let start = page * ITEMS_PER_PAGE;
        let slice = &items[start..(start + ITEMS_PER_PAGE).min(items.len())];

        header.push(String::new());
        for item in slice {
            let safe_name = shorten(&item.name.replace(['`', '\n', '\r'], " "), 80);
            if item.is_dir {
                let stats = if item.file_count == 0 {
                    "empty".to_string()
                } else {
                    format!(
                        "{} · {}",
                        count(item.file_count, "file"),
                        format_bytes(item.size)
                    )
                };
                header.push(format!("- 📁 **`{safe_name}/`** — {stats}"));
            } else {
                let ic = FileKind::from_path(&item.rel_path).emoji();
                let ts = if item.modified_at > 0 {
                    format!(" · <t:{}:R>", item.modified_at)
                } else {
                    String::new()
                };
                header.push(format!(
                    "- {ic} **`{safe_name}`** — {}{ts}",
                    format_bytes(item.size)
                ));
            }
        }
        if total_pages > 1 {
            header.push(format!("-# Page {} of {total_pages}", page + 1));
        }

        children.push(v2_text(shorten(&header.join("\n"), 3900)));
        children.push(v2_separator());

        let options: Vec<_> = slice
            .iter()
            .map(|item| {
                let item_ref = encode_ref(&item.rel_path);
                let (val, ic, label, desc) = if item.is_dir {
                    let desc = if item.file_count == 0 {
                        "Folder · empty".to_string()
                    } else {
                        format!(
                            "Folder · {} · {}",
                            count(item.file_count, "file"),
                            format_bytes(item.size)
                        )
                    };
                    (
                        format!("d:{item_ref}"),
                        "📁",
                        format!("{}/", item.name),
                        desc,
                    )
                } else {
                    let kind = FileKind::from_path(&item.rel_path);
                    (
                        format!("f:{item_ref}"),
                        kind.emoji(),
                        item.name.clone(),
                        format!(
                            "{} · {}",
                            kind.label(&item.rel_path),
                            format_bytes(item.size)
                        ),
                    )
                };
                menu_option(shorten(&label, 80), val)
                    .emoji(emoji(ic))
                    .description(shorten(&desc, 100))
            })
            .collect();

        let select = menu(format!("sandbox:ws:sel:{page}:{dir_ref}"), options)
            .placeholder("Open a folder or file…");
        children.push(menu_row(select));

        append_dir_buttons(&mut children, dir, &dir_ref, page, total_pages);
    }

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(ACCENT_WORKSPACE), children)])
}

fn append_dir_buttons(
    children: &mut Vec<Component>,
    dir: &str,
    dir_ref: &str,
    page: usize,
    total_pages: usize,
) {
    let mut nav = Vec::new();
    if !dir.is_empty() {
        let parent_ref = encode_ref(&parent_dir(dir));
        nav.push(
            button(
                format!("sandbox:ws:up:{parent_ref}"),
                "Up",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("⬆️")),
        );
        if dir.contains('/') {
            nav.push(button("sandbox:ws:root", "Root", ButtonStyle::Secondary).emoji(emoji("🏠")));
        }
    }
    if total_pages > 1 {
        nav.push(
            button(
                format!("sandbox:ws:prev:{}:{dir_ref}", page.saturating_sub(1)),
                "Prev",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("◀"))
            .disabled(page == 0),
        );
        nav.push(
            button(
                format!(
                    "sandbox:ws:next:{}:{dir_ref}",
                    (page + 1).min(total_pages - 1)
                ),
                "Next",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("▶"))
            .disabled(page + 1 >= total_pages),
        );
    }

    let mut actions = vec![
        button(
            format!("sandbox:ws:refresh:{page}:{dir_ref}"),
            "Refresh",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
    ];
    if !dir.is_empty() {
        actions.push(
            button(
                format!("sandbox:ws:del_ask:d:{dir_ref}"),
                "Delete Folder",
                ButtonStyle::Danger,
            )
            .emoji(emoji("🗑")),
        );
    }
    actions.push(dashboard_back_button());

    if nav.is_empty() {
        children.push(buttons(actions));
    } else if nav.len() + actions.len() <= 5 {
        nav.extend(actions);
        children.push(buttons(nav));
    } else {
        children.push(buttons(nav));
        children.push(buttons(actions));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_file_view(
    is_guild: bool,
    entry: &WorkspaceEntry,
    used_bytes: u64,
    quota_bytes: u64,
    preview: Option<&TextPreview>,
    requested_page: usize,
    upload_limit: u64,
    notice: Option<&str>,
) -> Draft {
    let kind = FileKind::from_path(&entry.path);
    let name = file_name_of(&entry.path);
    let ts = if entry.modified_at > 0 {
        format!(" · modified <t:{}:R>", entry.modified_at)
    } else {
        String::new()
    };

    let mut header = vec![
        format!("### {} {}", kind.emoji(), shorten(name, 80)),
        format!("`{}`", display_path(&entry.path, false)),
        format!(
            "-# {} · {}{ts} · Workspace {}",
            kind.label(&entry.path),
            format_bytes(entry.size),
            usage_line(used_bytes, quota_bytes)
        ),
    ];
    if let Some(n) = notice {
        header.push(String::new());
        header.push(shorten(n, 240));
    }

    let header_text = shorten(&header.join("\n"), 1200);
    let header_chars = header_text.chars().count();
    let mut children: Vec<Component> = vec![v2_text(header_text)];
    let mut total_pages = 1usize;
    let mut current_page = 0usize;

    if entry.size == 0 {
        children.push(v2_text("*(Empty file — 0 B)*"));
    } else if let Some(tp) = preview {
        let pages = paginate_text(&tp.text, PREVIEW_CHUNK_CHARS);
        total_pages = pages.len().max(1);
        current_page = requested_page.min(total_pages - 1);
        let chunk = pages.get(current_page).map(String::as_str).unwrap_or("");
        let lang = match kind {
            FileKind::Text { lang } => lang,
            _ => "",
        };
        let mut footer_parts = Vec::new();
        if total_pages > 1 {
            footer_parts.push(format!("Page {} of {total_pages}", current_page + 1));
        }
        if tp.truncated {
            if entry.size > upload_limit {
                footer_parts.push(format!(
                    "Preview capped at {} · exceeds Discord's {} upload limit",
                    format_bytes(PREVIEW_READ_BYTES as u64),
                    format_bytes(upload_limit)
                ));
            } else {
                footer_parts.push(format!(
                    "Preview capped at {} — use Download for the full {}",
                    format_bytes(PREVIEW_READ_BYTES as u64),
                    format_bytes(entry.size)
                ));
            }
        }
        let footer = if footer_parts.is_empty() {
            String::new()
        } else {
            format!("\n-# {}", footer_parts.join(" · "))
        };
        // Enforce Discord's 4,000-char total V2 TextDisplay budget even when `escape_code_fence`
        // expands triple backticks by +33%.
        let fence_overhead = 3 + lang.chars().count() + 1 + 4 + footer.chars().count();
        let max_safe_chunk = 3900usize
            .saturating_sub(header_chars)
            .saturating_sub(fence_overhead);
        let safe_chunk = shorten(&escape_code_fence(chunk), max_safe_chunk);
        let body = format!("```{lang}\n{safe_chunk}\n```{footer}");
        children.push(v2_text(body));
    } else {
        let hint = if entry.size > upload_limit {
            format!(
                "⚠️ This file ({}) exceeds Discord's {} upload limit for this {}.",
                format_bytes(entry.size),
                format_bytes(upload_limit),
                if is_guild { "server" } else { "DM" }
            )
        } else if kind.is_inline_discord_media() {
            "Press **Open / Download** below to receive this file privately in Discord — images, audio, and video preview and play inline.".to_string()
        } else {
            "Binary file — press **Download** below to receive a private copy in Discord."
                .to_string()
        };
        children.push(v2_text(hint));
    }

    children.push(v2_separator());

    let file_ref = encode_ref(&entry.path);
    let parent_ref = encode_ref(&parent_dir(&entry.path));

    if total_pages > 1 {
        let pager = vec![
            button(
                format!(
                    "sandbox:ws:fprev:{}:{file_ref}",
                    current_page.saturating_sub(1)
                ),
                "Prev",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("◀"))
            .disabled(current_page == 0),
            button(
                format!(
                    "sandbox:ws:fnext:{}:{file_ref}",
                    (current_page + 1).min(total_pages - 1)
                ),
                "Next",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("▶"))
            .disabled(current_page + 1 >= total_pages),
        ];
        children.push(buttons(pager));
    }

    let dl_label = if kind.is_inline_discord_media() {
        "Open / Download"
    } else {
        "Download"
    };
    let can_download = entry.size > 0 && entry.size <= upload_limit;

    let action_row = vec![
        button(
            format!("sandbox:ws:up:{parent_ref}"),
            "Back",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬅️")),
        button(
            format!("sandbox:ws:dl:{file_ref}"),
            dl_label,
            ButtonStyle::Primary,
        )
        .emoji(emoji("📎"))
        .disabled(!can_download),
        button(
            format!("sandbox:ws:share:{file_ref}"),
            "Share",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("📢"))
        .disabled(!can_download),
        button(
            format!("sandbox:ws:del_ask:f:{file_ref}"),
            "Delete",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🗑️")),
        button(
            format!("sandbox:ws:frefresh:{current_page}:{file_ref}"),
            "Refresh",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
        dashboard_back_button(),
    ];
    children.push(buttons(action_row));

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(ACCENT_WORKSPACE), children)])
}

fn render_delete_confirm_view(is_dir: bool, path: &str, summary: &str) -> Draft {
    let target_ref = encode_ref(path);
    let kind_code = if is_dir { "d" } else { "f" };
    let heading = if is_dir {
        "### 🗑 Delete Folder?"
    } else {
        "### 🗑 Delete File?"
    };
    let warning = if is_dir {
        "This permanently deletes the folder and everything inside it from `/workspace`."
    } else {
        "This permanently removes the file from `/workspace`."
    };
    let body = format!(
        "{heading}\n`{}` ({summary})\n\n{warning}",
        display_path(path, is_dir)
    );
    let row = vec![
        button(
            format!("sandbox:ws:del_yes:{kind_code}:{target_ref}"),
            "Confirm Delete",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🗑")),
        button(
            format!("sandbox:ws:del_no:{kind_code}:{target_ref}"),
            "Cancel",
            ButtonStyle::Secondary,
        ),
    ];

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT_DANGER),
            vec![v2_text(body), v2_separator(), buttons(row)],
        )])
}

/// Breaks any embedded triple-backticks with a zero-width space so code blocks stay closed.
fn escape_code_fence(s: &str) -> String {
    s.replace("```", "`\u{200B}``")
}

/// Splits `text` into pages of at most `max_chars` characters, preferring newline breaks.
fn paginate_text(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.is_empty() {
        return Vec::new();
    }
    let mut pages = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for line in text.split('\n') {
        let line_len = line.chars().count();
        if current_len == 0 && line_len <= max_chars {
            current.push_str(line);
            current_len = line_len;
            continue;
        }
        if current_len > 0 && current_len + 1 + line_len <= max_chars {
            current.push('\n');
            current.push_str(line);
            current_len += 1 + line_len;
            continue;
        }
        if !current.is_empty() {
            pages.push(std::mem::take(&mut current));
            current_len = 0;
        }
        if line_len <= max_chars {
            current.push_str(line);
            current_len = line_len;
        } else {
            let chars: Vec<char> = line.chars().collect();
            for chunk in chars.chunks(max_chars) {
                let s: String = chunk.iter().collect();
                if chunk.len() == max_chars {
                    pages.push(s);
                } else {
                    current = s;
                    current_len = chunk.len();
                }
            }
        }
    }
    if !current.is_empty() {
        pages.push(current);
    }
    pages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use twilight_model::channel::message::MessageFlags;

    fn entry(path: &str, is_dir: bool, size: u64, modified_at: i64) -> WorkspaceEntry {
        WorkspaceEntry {
            path: path.to_string(),
            is_dir,
            size,
            modified_at,
        }
    }

    fn collect_custom_ids(components: &[Component], out: &mut Vec<String>) {
        for c in components {
            match c {
                Component::Container(ct) => collect_custom_ids(&ct.components, out),
                Component::ActionRow(row) => collect_custom_ids(&row.components, out),
                Component::Button(b) => {
                    if let Some(id) = &b.custom_id {
                        out.push(id.clone());
                    }
                }
                Component::SelectMenu(m) => {
                    out.push(m.custom_id.clone());
                }
                _ => {}
            }
        }
    }

    fn collect_text_displays(components: &[Component], out: &mut Vec<String>) {
        for c in components {
            match c {
                Component::Container(ct) => collect_text_displays(&ct.components, out),
                Component::TextDisplay(t) => out.push(t.content.clone()),
                _ => {}
            }
        }
    }

    fn assert_valid_v2_ephemeral(draft: &Draft) {
        let flags = draft.flags.expect("flags set");
        assert!(flags.contains(MessageFlags::IS_COMPONENTS_V2));
        assert!(flags.contains(MessageFlags::EPHEMERAL));
        let comps = draft.components.as_ref().expect("components present");

        let mut ids = Vec::new();
        collect_custom_ids(comps, &mut ids);
        let mut seen = HashSet::new();
        for id in &ids {
            assert!(
                id.len() <= 100,
                "custom_id exceeds 100 chars ({}): {id}",
                id.len()
            );
            assert!(seen.insert(id), "duplicate custom_id in message: {id}");
        }

        let mut texts = Vec::new();
        collect_text_displays(comps, &mut texts);
        for t in &texts {
            assert!(
                t.chars().count() <= 4000,
                "TextDisplay exceeds 4000 chars ({})",
                t.chars().count()
            );
        }
    }

    #[test]
    fn path_refs_round_trip_short_long_and_colon_paths() {
        assert_eq!(encode_ref(""), "");
        assert_eq!(decode_ref("").as_deref(), Some(""));

        let short = "audio/mix.mp3";
        let short_ref = encode_ref(short);
        assert_eq!(short_ref, short);
        assert_eq!(decode_ref(&short_ref).as_deref(), Some(short));

        let with_colon = "exports/2026-12-15T10:30:00.wav";
        let colon_ref = encode_ref(with_colon);
        assert!(colon_ref.starts_with('@'));
        assert_eq!(decode_ref(&colon_ref).as_deref(), Some(with_colon));

        let long = "nested/".repeat(15) + "really_long_filename_here.json";
        let long_ref = encode_ref(&long);
        assert!(long_ref.starts_with('@'));
        assert!(long_ref.len() <= 24);
        assert_eq!(decode_ref(&long_ref).as_deref(), Some(long.as_str()));

        // Traversal attempts must never decode.
        assert_eq!(decode_ref("../etc/passwd"), None);
        assert_eq!(decode_ref("/etc/passwd"), None);
    }

    #[test]
    fn direct_children_groups_folders_first_and_rolls_up_sizes() {
        let entries = vec![
            entry("audio/", true, 0, 100),
            entry("audio/stems/", true, 0, 150),
            entry("audio/stems/bass.wav", false, 2000, 200),
            entry("audio/mix.mp3", false, 1000, 180),
            entry("notes.md", false, 42, 300),
            entry("empty_dir/", true, 0, 50),
        ];

        let root = direct_children("", &entries);
        assert_eq!(root.len(), 3);
        assert!(root[0].is_dir);
        assert_eq!(root[0].name, "audio");
        assert_eq!(root[0].file_count, 2);
        assert_eq!(root[0].size, 3000);
        assert_eq!(root[0].modified_at, 200);

        assert!(root[1].is_dir);
        assert_eq!(root[1].name, "empty_dir");
        assert_eq!(root[1].file_count, 0);
        assert_eq!(root[1].size, 0);

        assert!(!root[2].is_dir);
        assert_eq!(root[2].name, "notes.md");
        assert_eq!(root[2].size, 42);

        let sub = direct_children("audio", &entries);
        assert_eq!(sub.len(), 2);
        assert!(sub[0].is_dir);
        assert_eq!(sub[0].name, "stems");
        assert_eq!(sub[0].rel_path, "audio/stems");
        assert_eq!(sub[0].file_count, 1);
        assert_eq!(sub[0].size, 2000);

        assert!(!sub[1].is_dir);
        assert_eq!(sub[1].name, "mix.mp3");
        assert_eq!(sub[1].rel_path, "audio/mix.mp3");
    }

    #[test]
    fn parse_ws_action_covers_all_routes() {
        assert_eq!(
            parse_ws_action("ws:root"),
            Some(WsAction::Dir {
                dir: String::new(),
                page: 0
            })
        );
        assert_eq!(
            parse_ws_action("ws:up:audio"),
            Some(WsAction::Dir {
                dir: "audio".into(),
                page: 0
            })
        );
        assert_eq!(
            parse_ws_action("ws:next:2:audio/stems"),
            Some(WsAction::Dir {
                dir: "audio/stems".into(),
                page: 2
            })
        );
        assert_eq!(
            parse_ws_action("ws:sel:1:"),
            Some(WsAction::Select {
                dir: String::new(),
                page: 1
            })
        );
        assert_eq!(
            parse_ws_action("ws:fnext:1:notes.md"),
            Some(WsAction::File {
                path: "notes.md".into(),
                page: 1
            })
        );
        assert_eq!(
            parse_ws_action("ws:dl:audio/mix.mp3"),
            Some(WsAction::Download {
                path: "audio/mix.mp3".into()
            })
        );
        assert_eq!(
            parse_ws_action("ws:del_ask:d:audio"),
            Some(WsAction::DeleteAsk {
                is_dir: true,
                path: "audio".into()
            })
        );
        assert_eq!(
            parse_ws_action("ws:del_yes:f:notes.md"),
            Some(WsAction::DeleteConfirm {
                is_dir: false,
                path: "notes.md".into()
            })
        );
        assert_eq!(
            parse_ws_action("ws:del_no:f:notes.md"),
            Some(WsAction::DeleteCancel {
                is_dir: false,
                path: "notes.md".into()
            })
        );
        // Empty target on file/delete/download is rejected.
        assert_eq!(parse_ws_action("ws:dl:"), None);
        assert_eq!(parse_ws_action("ws:del_yes:d:"), None);
        assert_eq!(parse_ws_action("ws:frefresh:0:"), None);
    }

    #[test]
    fn dir_view_renders_valid_v2_at_root_and_nested_paginated() {
        let mut entries = Vec::new();
        for idx in 0..15 {
            entries.push(entry(
                &format!("a/b/file_{idx:02}.txt"),
                false,
                1024 * (idx as u64 + 1),
                1_700_000_000 + idx,
            ));
        }
        let resp = WorkspaceResponse {
            used_bytes: 512_000,
            quota_bytes: 4 * 1024 * 1024 * 1024,
            entries,
            content: None,
            truncated: false,
            deleted: false,
            byte_size: 0,
        };

        let root_draft = render_dir_view(true, "", &resp, 0, None);
        assert_valid_v2_ephemeral(&root_draft);

        let nested_draft = render_dir_view(true, "a/b", &resp, 0, Some("🗑️ Deleted old.txt."));
        assert_valid_v2_ephemeral(&nested_draft);

        let mut ids = Vec::new();
        collect_custom_ids(nested_draft.components.as_ref().unwrap(), &mut ids);
        assert!(ids.iter().any(|id| id == "sandbox:ws:up:a"));
        assert!(ids.iter().any(|id| id == "sandbox:ws:root"));
        assert!(ids.iter().any(|id| id == "sandbox:ws:del_ask:d:a/b"));
        assert!(ids.iter().any(|id| id == "dashboard:home"));
    }

    #[test]
    fn file_view_renders_text_preview_and_binary_media_cleanly() {
        let text_entry = entry("scripts/run.py", false, 5000, 1_700_000_000);
        let big_code = "print('hello ```world```')\n".repeat(120);
        let preview = TextPreview {
            text: big_code,
            truncated: true,
        };
        let text_draft = render_file_view(
            true,
            &text_entry,
            5000,
            4 * 1024 * 1024 * 1024,
            Some(&preview),
            0,
            10 * 1024 * 1024,
            None,
        );
        assert_valid_v2_ephemeral(&text_draft);

        let mut texts = Vec::new();
        collect_text_displays(text_draft.components.as_ref().unwrap(), &mut texts);
        assert!(texts.iter().any(|t| t.contains("```python\n")));
        assert!(texts.iter().any(|t| !t.contains("```world```")));

        let audio_entry = entry("audio/track.mp3", false, 2_500_000, 1_700_000_000);
        let audio_draft = render_file_view(
            true,
            &audio_entry,
            2_500_000,
            4 * 1024 * 1024 * 1024,
            None,
            0,
            10 * 1024 * 1024,
            None,
        );
        assert_valid_v2_ephemeral(&audio_draft);
        let mut ids = Vec::new();
        collect_custom_ids(audio_draft.components.as_ref().unwrap(), &mut ids);
        assert!(ids.iter().any(|id| id == "sandbox:ws:dl:audio/track.mp3"));
        assert!(
            ids.iter()
                .any(|id| id == "sandbox:ws:del_ask:f:audio/track.mp3")
        );
    }

    #[test]
    fn delete_confirm_view_is_valid_and_two_step() {
        let file_confirm = render_delete_confirm_view(false, "audio/track.mp3", "2.4 MB");
        assert_valid_v2_ephemeral(&file_confirm);
        let mut ids = Vec::new();
        collect_custom_ids(file_confirm.components.as_ref().unwrap(), &mut ids);
        assert_eq!(
            ids,
            vec![
                "sandbox:ws:del_yes:f:audio/track.mp3",
                "sandbox:ws:del_no:f:audio/track.mp3"
            ]
        );

        let dir_confirm = render_delete_confirm_view(true, "audio/stems", "4 file(s) · 8.1 MB");
        assert_valid_v2_ephemeral(&dir_confirm);
    }

    #[test]
    fn oversized_and_empty_files_disable_download_and_explain_why() {
        let limit = 10 * 1024 * 1024;
        let empty = entry("empty.txt", false, 0, 1_700_000_000);
        let empty_draft = render_file_view(
            true,
            &empty,
            0,
            4 * 1024 * 1024 * 1024,
            None,
            0,
            limit,
            None,
        );
        assert_valid_v2_ephemeral(&empty_draft);
        let j = serde_json::to_value(empty_draft.components.as_ref().unwrap()).unwrap();
        let row = j[0]["components"][3]["components"].as_array().unwrap();
        let dl_btn = row
            .iter()
            .find(|b| b["custom_id"] == "sandbox:ws:dl:empty.txt")
            .unwrap();
        assert_eq!(dl_btn["disabled"], true);

        let huge_log = entry("huge.log", false, 20 * 1024 * 1024, 1_700_000_000);
        let tp = TextPreview {
            text: "line\n".repeat(10),
            truncated: true,
        };
        let huge_draft = render_file_view(
            true,
            &huge_log,
            20 * 1024 * 1024,
            4 * 1024 * 1024 * 1024,
            Some(&tp),
            0,
            limit,
            None,
        );
        assert_valid_v2_ephemeral(&huge_draft);
        let mut texts = Vec::new();
        collect_text_displays(huge_draft.components.as_ref().unwrap(), &mut texts);
        assert!(texts.iter().any(|t| t.contains("exceeds Discord's")));
        let hj = serde_json::to_value(huge_draft.components.as_ref().unwrap()).unwrap();
        let hrow = hj[0]["components"][3]["components"].as_array().unwrap();
        let hdl_btn = hrow
            .iter()
            .find(|b| b["custom_id"] == "sandbox:ws:dl:huge.log")
            .unwrap();
        assert_eq!(hdl_btn["disabled"], true);

        let offline = render_unavailable_view(true, "connection refused");
        assert_valid_v2_ephemeral(&offline);
    }
}
