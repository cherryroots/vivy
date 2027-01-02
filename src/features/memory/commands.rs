//! Components V2 Memory browser for `/dashboard` (view, paginate, edit, download,
//! delete, and forget), with backwards-compatible handlers for older confirmation buttons.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use chrono::Utc;
use tracing::info;
use twilight_model::channel::message::component::{
    ButtonStyle, Component, Label, TextInput, TextInputStyle,
};

use super::folder::{self, Folder, ROOT};
use super::{recall, store};
use crate::core::{
    BotCtx, ComponentInteraction, ModalInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{
    Draft, Modal, UserId, button, buttons, dashboard_back_button, display_name, emoji, menu,
    menu_option, menu_row, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::{count, shorten};

/// Characters shown per page in the Memory Components V2 browser.
const PAGE_CHUNK_CHARS: usize = 1800;
/// Maximum file length editable inside a Discord modal TextInput.
const MAX_MODAL_EDIT_CHARS: usize = 4000;
/// Accent color for the Memory Components V2 card (unified on `VIVY_TEAL`).
const ACCENT_MEMORY: u32 = crate::util::discord::VIVY_TEAL;
const ACCENT_DANGER: u32 = 0xED4245;
/// Maximum inline path length embedded directly in a custom_id before falling back to a token.
const MAX_INLINE_PATH_BYTES: usize = 64;

static PATH_TOKENS: LazyLock<Mutex<HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn encode_path_ref(path: &str) -> String {
    if path.len() <= MAX_INLINE_PATH_BYTES {
        path.to_string()
    } else {
        let mut map = PATH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((&existing_id, _)) = map.iter().find(|(_, p)| p.as_str() == path) {
            return format!("@{existing_id}");
        }
        let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if map.len() > 512 {
            // Keep memory bounded if many ultra-long paths are browsed.
            let cutoff = id.saturating_sub(256);
            map.retain(|&k, _| k >= cutoff);
        }
        map.insert(id, path.to_string());
        format!("@{id}")
    }
}

fn decode_path_ref(raw: &str) -> Option<String> {
    if let Some(id_str) = raw.strip_prefix('@') {
        let id: u64 = id_str.parse().ok()?;
        let map = PATH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
        return map.get(&id).cloned();
    }
    folder::clean_path(raw).ok()
}

/// Returns a short one-line summary for `/dashboard`'s overview card.
pub async fn dashboard_summary(bot: &BotCtx, guild: Option<u64>, user: u64) -> Result<String> {
    let scope = store::scope(guild, user);
    let own = own_area_for(guild, user);
    let in_guild = guild.is_some();
    let (total, own_files) = bot
        .db
        .read(move |conn| {
            let total = store::count_files(conn, &scope)?;
            let own_files = if in_guild && total > 0 {
                let prefix = format!("{own}/");
                let n: i64 = conn.query_row(
                    "SELECT count(*) FROM memory_files
                     WHERE scope = ?1 AND (path = ?2 OR substr(path, 1, length(?3)) = ?3)",
                    rusqlite::params![scope, own, prefix],
                    |row| row.get(0),
                )?;
                n as usize
            } else {
                0
            };
            Ok((total, own_files))
        })
        .await?;
    if total == 0 {
        return Ok("No notes saved yet".to_string());
    }
    if in_guild {
        Ok(format!(
            "{} ({} about you)",
            count(total, "note"),
            own_files
        ))
    } else {
        Ok(count(total, "private note"))
    }
}

/// Resolves cached Discord display names for all user IDs appearing under `/memories/users/<id>/`.
fn resolve_user_names(bot: &BotCtx, folder: &Folder) -> HashMap<u64, String> {
    let mut names = HashMap::new();
    for path in folder.keys() {
        if let Some(rest) = path.strip_prefix("/memories/users/")
            && let Some(uid_str) = rest.split('/').next()
            && let Ok(uid) = uid_str.parse::<u64>()
            && !names.contains_key(&uid)
            && let Some(cached) = bot.cache.user(UserId::new(uid))
        {
            names.insert(uid, display_name(&cached).to_string());
        }
    }
    names
}

/// Returns the initial path for `/dashboard → Memory`: auto-opens `about.md` when it is
/// the sole file in `About you` so the user immediately sees the Edit button.
fn default_browse_path(folder: &Folder, guild: Option<u64>, user: u64) -> String {
    let own = own_area_for(guild, user);
    let about = format!("{own}/about.md");
    if matching_count(folder, &own) == 1 && folder.contains_key(&about) {
        about
    } else {
        own
    }
}

/// Renders the Memory tab inside `/dashboard`.
pub async fn render_dashboard(
    bot: &BotCtx,
    guild: Option<u64>,
    user: u64,
    is_admin: bool,
    is_owner: bool,
) -> Result<Draft> {
    let folder = load_in(bot, guild, user).await?;
    let names = resolve_user_names(bot, &folder);
    let path = default_browse_path(&folder, guild, user);
    Ok(render_browser_draft_with(
        &folder, &path, 0, 0, guild, user, is_admin, is_owner, None, &names,
    ))
}

/// The reply after everything about a person was forgotten.
const FORGOTTEN: &str = "Done. I've forgotten what I saved about you here. \
    Notes other people or the server's own files may still mention you; \
    an admin can remove those from Memory in `/dashboard`.";

/// Handles all Memory buttons and select menus:
/// - `bsel`: scope/file Select Menu
/// - `bpage:<page>:<path_ref>`: pagination
/// - `bedit:<path_ref>`: open Edit modal
/// - `bdl:<path_ref>`: download full `.md` attachment
/// - `bdel_ask:<path_ref>` / `bdel_yes:<path_ref>` / `bdel_no:<path_ref>`: inline 2-step delete
/// - `forget:<user>` / `keep:<user>` / `delok:...` / `delno:...`: legacy confirmation buttons
pub async fn on_component(bot: &BotCtx, i: &ComponentInteraction, action: &str) -> Result<()> {
    let user = i.user.id.get();
    let guild = i.guild_id.map(|g| g.get());
    let is_owner = bot.is_owner(i.user.id);
    let is_admin = bot.can_admin(i.user.id);

    if action == "bsel" {
        let raw = i
            .values
            .first()
            .ok_or_else(|| user_error("Pick a file or folder first."))?;
        let folder = load_in(bot, guild, user).await?;
        let names = resolve_user_names(bot, &folder);
        if let Some(rest) = raw.strip_prefix("__mpage:") {
            let Some((mp_str, path_ref)) = rest.split_once(':') else {
                return Err(user_error(
                    "That menu expired. Reopen Memory in `/dashboard`.",
                ));
            };
            let menu_page: usize = mp_str.parse().unwrap_or(0);
            let path = decode_path_ref(path_ref)
                .unwrap_or_else(|| default_browse_path(&folder, guild, user));
            let draft = render_browser_draft_with(
                &folder, &path, 0, menu_page, guild, user, is_admin, is_owner, None, &names,
            );
            i.create_response(bot, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        }
        let path = decode_path_ref(raw)
            .ok_or_else(|| user_error("That menu expired. Reopen Memory in `/dashboard`."))?;
        let draft = render_browser_draft_with(
            &folder, &path, 0, 0, guild, user, is_admin, is_owner, None, &names,
        );
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
        return Ok(());
    }

    if action == "bnew" {
        let modal = build_new_note_modal(guild, user);
        i.create_response(bot, Response::Modal(modal)).await?;
        return Ok(());
    }

    if let Some(rest) = action.strip_prefix("bpage:") {
        let Some((page_str, path_ref)) = rest.split_once(':') else {
            return Err(user_error("That button is broken."));
        };
        let page: usize = page_str
            .parse()
            .map_err(|_| user_error("That button is broken."))?;
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That button expired. Reopen Memory in `/dashboard`."))?;
        let folder = load_in(bot, guild, user).await?;
        let names = resolve_user_names(bot, &folder);
        let draft = render_browser_draft_with(
            &folder, &path, page, 0, guild, user, is_admin, is_owner, None, &names,
        );
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
        return Ok(());
    }

    if let Some(path_ref) = action.strip_prefix("bedit:") {
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That button expired. Reopen Memory in `/dashboard`."))?;
        if !can_edit_path(guild, user, is_admin, is_owner, &path) {
            return Err(user_error(edit_permission_error(&path)));
        }
        let folder = load_in(bot, guild, user).await?;
        let Some(content) = folder.get(&path) else {
            return Err(user_error(format!("There's no file at {path}.")));
        };
        if content.chars().count() > MAX_MODAL_EDIT_CHARS {
            return Err(user_error(format!(
                "This file is over {MAX_MODAL_EDIT_CHARS} characters, which exceeds Discord's edit modal limit. Use Download .md or ask Vivy to edit a section."
            )));
        }
        let modal = build_edit_modal(&path, content);
        i.create_response(bot, Response::Modal(modal)).await?;
        return Ok(());
    }

    if let Some(path_ref) = action.strip_prefix("bdel_ask:") {
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That button expired. Reopen Memory in `/dashboard`."))?;
        if !can_edit_path(guild, user, is_admin, is_owner, &path) {
            return Err(user_error(delete_permission_error(&path)));
        }
        let folder = load_in(bot, guild, user).await?;
        let names = resolve_user_names(bot, &folder);
        let files = matching_count(&folder, &path);
        if files == 0 {
            let draft = render_browser_draft_with(
                &folder,
                &path,
                0,
                0,
                guild,
                user,
                is_admin,
                is_owner,
                Some("There is nothing left to delete here."),
                &names,
            );
            i.create_response(bot, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        }
        let draft = render_delete_confirm_v2(&folder, &path, files, guild, user, &names);
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
        return Ok(());
    }

    if let Some(path_ref) = action.strip_prefix("bdel_yes:") {
        let path = decode_path_ref(path_ref).ok_or_else(|| {
            user_error("That confirmation expired. Reopen Memory in `/dashboard`.")
        })?;
        if !can_edit_path(guild, user, is_admin, is_owner, &path) {
            return Err(user_error(delete_permission_error(&path)));
        }
        let removed = remove_in(bot, guild, user, &path).await?;
        let own = own_area_for(guild, user);
        let note = if path == own && removed > 0 {
            format!("🧹 {FORGOTTEN}")
        } else {
            match removed {
                0 => format!("There was nothing at `{path}`."),
                1 => format!("🗑️ Deleted `{path}`."),
                n => format!("🗑️ Deleted `{path}` ({n} files)."),
            }
        };
        let folder = load_in(bot, guild, user).await?;
        let names = resolve_user_names(bot, &folder);
        let next_path = if folder.contains_key(&path) || matching_count(&folder, &path) > 0 {
            path
        } else {
            default_browse_path(&folder, guild, user)
        };
        let draft = render_browser_draft_with(
            &folder,
            &next_path,
            0,
            0,
            guild,
            user,
            is_admin,
            is_owner,
            Some(&note),
            &names,
        );
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
        return Ok(());
    }

    if let Some(path_ref) = action.strip_prefix("bdel_no:") {
        let folder = load_in(bot, guild, user).await?;
        let names = resolve_user_names(bot, &folder);
        let path =
            decode_path_ref(path_ref).unwrap_or_else(|| default_browse_path(&folder, guild, user));
        let draft = render_browser_draft_with(
            &folder, &path, 0, 0, guild, user, is_admin, is_owner, None, &names,
        );
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
        return Ok(());
    }

    if let Some(path_ref) = action.strip_prefix("bdl:") {
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That button expired. Reopen Memory in `/dashboard`."))?;
        let folder = load_in(bot, guild, user).await?;
        let text = dump(&folder, &path);
        if text.is_empty() {
            return Err(user_error(format!("There's nothing at {path}.")));
        }
        let draft = Draft::new()
            .content(format!("📎 **{path}**"))
            .file(file_name(&path), text.into_bytes())
            .allowed_mentions(no_pings())
            .ephemeral();
        i.create_response(bot, Response::Message(draft)).await?;
        return Ok(());
    }

    if let Some(rest) = action.strip_prefix("delok:") {
        let Some((owner_str, path_ref)) = rest.split_once(':') else {
            return Err(user_error("That button is broken."));
        };
        let owner: u64 = owner_str
            .parse()
            .map_err(|_| user_error("That button is broken."))?;
        if user != owner {
            return Err(user_error("Only the person who asked can press this."));
        }
        let path = decode_path_ref(path_ref).ok_or_else(|| {
            user_error("That confirmation expired. Reopen Memory in `/dashboard`.")
        })?;
        authorize_legacy_delete(guild, user, owner, is_admin, is_owner, &path)
            .map_err(user_error)?;
        let removed = remove_in(bot, guild, user, &path).await?;
        let text = match removed {
            0 => format!("There's nothing at {path}."),
            1 => format!("Deleted {path}."),
            n => format!("Deleted {path} ({n} files)."),
        };
        let response = Draft::new()
            .content(text)
            .components(Vec::new())
            .allowed_mentions(no_pings());
        i.create_response(bot, Response::UpdateMessage(response))
            .await?;
        return Ok(());
    }

    if let Some(owner_str) = action.strip_prefix("delno:") {
        let owner: u64 = owner_str
            .parse()
            .map_err(|_| user_error("That button is broken."))?;
        if user != owner {
            return Err(user_error("Only the person who asked can press this."));
        }
        let response = Draft::new()
            .content("Delete cancelled.")
            .components(Vec::new());
        i.create_response(bot, Response::UpdateMessage(response))
            .await?;
        return Ok(());
    }

    // Legacy / `/memory forget` confirmation buttons: `forget:<user>` or `keep:<user>`.
    let (verb, owner_str) = action.split_once(':').unwrap_or((action, ""));
    let owner: u64 = owner_str
        .parse()
        .map_err(|_| user_error("That button is broken."))?;
    if user != owner {
        return Err(user_error("Only the person who asked can press this."));
    }
    let text = match verb {
        "forget" => {
            let area = own_area_for(guild, owner);
            remove_in(bot, guild, owner, &area).await?;
            FORGOTTEN
        }
        _ => "Kept everything.",
    };
    let response = Draft::new().content(text).components(Vec::new());
    i.create_response(bot, Response::UpdateMessage(response))
        .await?;
    Ok(())
}

/// Handles Memory modal submissions: `edit:<path_ref>` and `new`.
pub async fn on_modal(bot: &BotCtx, m: &ModalInteraction, action: &str) -> Result<()> {
    let user = m.user.id.get();
    let guild = m.guild_id.map(|g| g.get());
    let is_owner = bot.is_owner(m.user.id);
    let is_admin = bot.can_admin(m.user.id);

    let (path, is_new) = if action == "new" {
        let raw_name = m
            .inputs
            .iter()
            .find(|(k, _)| k == "name")
            .map(|(_, v)| v.trim())
            .unwrap_or_default();
        if raw_name.is_empty() {
            return Err(user_error(
                "Enter a note filename (e.g. `about.md` or `games.md`).",
            ));
        }
        let name = if raw_name.contains('.') {
            raw_name.to_string()
        } else {
            format!("{raw_name}.md")
        };
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(user_error("Use a simple filename without `/` or `..`."));
        }
        let own = own_area_for(guild, user);
        let full = folder::clean_path(&format!("{own}/{name}")).map_err(user_error)?;
        (full, true)
    } else if let Some(path_ref) = action.strip_prefix("edit:") {
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That form expired. Reopen Memory in `/dashboard`."))?;
        (path, false)
    } else {
        return Err(user_error("Unknown memory form."));
    };

    if !can_edit_path(guild, user, is_admin, is_owner, &path) {
        return Err(user_error(edit_permission_error(&path)));
    }

    let new_content = m
        .inputs
        .iter()
        .find(|(k, _)| k == "content")
        .map(|(_, v)| v.as_str())
        .unwrap_or_default()
        .trim_end()
        .to_string();
    if new_content.trim().is_empty() {
        return Err(user_error(
            "File content cannot be empty. Use the Delete button to remove a file.",
        ));
    }

    let scope = store::scope(guild, user);
    let save_scope = scope.clone();
    let target = path.clone();
    let content_to_save = new_content.clone();
    let (changed, fresh_folder) = bot
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let before = store::load(&tx, &save_scope)?;
            let dir_prefix = format!("{target}/");
            if before.keys().any(|k| k.starts_with(&dir_prefix)) {
                return Err(user_error(format!(
                    "`{target}` is now a directory and can't be overwritten as a file."
                )));
            }
            if before.keys().any(|k| {
                target.len() > k.len()
                    && target.starts_with(k.as_str())
                    && target.as_bytes().get(k.len()) == Some(&b'/')
            }) {
                return Err(user_error(format!(
                    "Cannot save `{target}` because an ancestor path is a file."
                )));
            }
            let mut after = before.clone();
            after.insert(target, content_to_save);
            folder::check_limits(&before, &after).map_err(user_error)?;
            let changed = store::save(
                &tx,
                &save_scope,
                &before,
                &after,
                user,
                Utc::now().timestamp(),
            )?;
            tx.commit()?;
            Ok((changed, after))
        })
        .await?;

    if changed > 0 {
        info!(scope = %scope, path = %path, user, "memory file edited via /memory modal");
        recall::refresh_paths_bg(bot, scope, vec![path.clone()]);
    }

    let note = if is_new {
        "➕ Saved new note."
    } else if changed > 0 {
        "✏️ Saved changes."
    } else {
        "No changes made."
    };
    let names = resolve_user_names(bot, &fresh_folder);
    let draft = render_browser_draft_with(
        &fresh_folder,
        &path,
        0,
        0,
        guild,
        user,
        is_admin,
        is_owner,
        Some(note),
        &names,
    );
    m.create_response(bot, Response::UpdateMessage(draft))
        .await?;
    Ok(())
}

fn build_new_note_modal(guild: Option<u64>, user: u64) -> Modal {
    let own = own_area_for(guild, user);
    let mut modal = Modal::new("memory:new", "Add Memory Note");
    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let name_input = TextInput {
        id: None,
        custom_id: "name".to_string(),
        label: None,
        max_length: Some(64),
        min_length: Some(1),
        placeholder: Some("about.md, games.md, preferences.md…".to_string()),
        required: Some(true),
        style: TextInputStyle::Short,
        value: Some("about.md".to_string()),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: shorten(&format!("Filename (under {own}/)"), 45),
        description: None,
        component: Box::new(Component::TextInput(name_input)),
    }));
    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let content_input = TextInput {
        id: None,
        custom_id: "content".to_string(),
        label: None,
        max_length: Some(MAX_MODAL_EDIT_CHARS as u16),
        min_length: Some(1),
        placeholder: Some("Write a short note for Vivy to remember about you…".to_string()),
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: None,
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Note content".to_string(),
        description: None,
        component: Box::new(Component::TextInput(content_input)),
    }));
    modal
}

fn build_edit_modal(path: &str, content: &str) -> Modal {
    let token = encode_path_ref(path);
    let title = shorten(&format!("Edit {}", file_name(path)), 45);
    let mut modal = Modal::new(format!("memory:edit:{token}"), title);
    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let input = TextInput {
        id: None,
        custom_id: "content".to_string(),
        label: None,
        max_length: Some(MAX_MODAL_EDIT_CHARS as u16),
        min_length: Some(1),
        placeholder: Some("Markdown memory note…".to_string()),
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: Some(content.to_string()),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: shorten(path, 45),
        description: None,
        component: Box::new(Component::TextInput(input)),
    }));
    modal
}

/// Renders the `/dashboard → Memory` paginated Components V2 browser for `path` at `page`.
#[allow(clippy::too_many_arguments)]
pub fn render_browser_draft(
    folder: &Folder,
    path: &str,
    page: usize,
    guild: Option<u64>,
    user: u64,
    is_admin: bool,
    is_owner: bool,
    note: Option<&str>,
) -> Draft {
    let empty = HashMap::new();
    render_browser_draft_with(
        folder, path, page, 0, guild, user, is_admin, is_owner, note, &empty,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_browser_draft_with(
    folder: &Folder,
    path: &str,
    page: usize,
    menu_page: usize,
    guild: Option<u64>,
    user: u64,
    is_admin: bool,
    is_owner: bool,
    note: Option<&str>,
    user_names: &HashMap<u64, String>,
) -> Draft {
    let is_single_file = folder.contains_key(path);
    let raw_text = if is_single_file {
        folder.get(path).cloned().unwrap_or_default()
    } else {
        dump(folder, path)
    };

    let (label_emoji, title) = friendly_label(path, guild, user, user_names);
    let chunks = if raw_text.is_empty() {
        Vec::new()
    } else {
        paginate_text(&raw_text, PAGE_CHUNK_CHARS)
    };
    let total_pages = chunks.len().max(1);
    let page = page.min(total_pages - 1);

    let mut header = note.map(|n| format!("{n}\n\n")).unwrap_or_default();
    if chunks.len() > 1 {
        header.push_str(&format!(
            "### {label_emoji} {title} — Page {}/{total_pages}\n-# `{path}`",
            page + 1
        ));
    } else {
        header.push_str(&format!("### {label_emoji} {title}\n-# `{path}`"));
    }

    let can_edit = can_edit_path(guild, user, is_admin, is_owner, path);
    let too_long_for_modal =
        is_single_file && can_edit && raw_text.chars().count() > MAX_MODAL_EDIT_CHARS;
    let mut body = match chunks.get(page) {
        Some(chunk) => format!("```md\n{}\n```", fence_safe(chunk)),
        None => {
            if path == own_area_for(guild, user) {
                "I haven't saved anything about you here yet. Click **Add Note** to add one!"
                    .to_string()
            } else {
                format!("There's nothing at `{path}`.")
            }
        }
    };
    if too_long_for_modal {
        body.push_str(&format!(
            "\n-# ✏️ Edit is disabled because this file exceeds Discord's {MAX_MODAL_EDIT_CHARS}-character modal limit — use Download .md or ask Vivy to edit a section."
        ));
    }

    let mut children = vec![v2_text(shorten(&format!("{header}\n\n{body}"), 3900))];
    children.push(v2_separator());

    let (options, placeholder) =
        build_browser_options(folder, path, menu_page, guild, user, user_names);
    if !options.is_empty() {
        let select = menu("memory:bsel", options).placeholder(placeholder);
        children.push(menu_row(select));
    }

    let path_ref = encode_path_ref(path);
    let mut nav_buttons = Vec::new();
    if chunks.len() > 1 {
        nav_buttons.push(
            button(
                format!("memory:bpage:{}:{path_ref}", page.saturating_sub(1)),
                "◀ Prev",
                ButtonStyle::Secondary,
            )
            .disabled(page == 0),
        );
        nav_buttons.push(
            button(
                format!("memory:noop:{page}"),
                format!("Page {} / {total_pages}", page + 1),
                ButtonStyle::Secondary,
            )
            .disabled(true),
        );
        nav_buttons.push(
            button(
                format!(
                    "memory:bpage:{}:{path_ref}",
                    (page + 1).min(total_pages - 1)
                ),
                "Next ▶",
                ButtonStyle::Secondary,
            )
            .disabled(page + 1 >= total_pages),
        );
    }

    let own = own_area_for(guild, user);
    let mut action_buttons = Vec::new();
    if is_single_file && can_edit {
        action_buttons.push(
            button(
                format!("memory:bedit:{path_ref}"),
                "Edit",
                ButtonStyle::Primary,
            )
            .emoji(emoji("✏️"))
            .disabled(too_long_for_modal),
        );
    }
    if path == own || path.starts_with(&format!("{own}/")) {
        action_buttons
            .push(button("memory:bnew", "Add Note", ButtonStyle::Secondary).emoji(emoji("➕")));
    }
    if !raw_text.is_empty() && can_edit {
        let (label, icon) = if path == own {
            ("Forget Me", "🧹")
        } else {
            ("Delete", "🗑️")
        };
        action_buttons.push(
            button(
                format!("memory:bdel_ask:{path_ref}"),
                label,
                ButtonStyle::Danger,
            )
            .emoji(emoji(icon)),
        );
    }
    if !raw_text.is_empty() {
        action_buttons.push(
            button(
                format!("memory:bdl:{path_ref}"),
                "Download .md",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("📎")),
        );
    }
    action_buttons.push(dashboard_back_button());

    // Pack cleanly with <= 5 buttons per row.
    if !nav_buttons.is_empty() && nav_buttons.len() + action_buttons.len() <= 5 {
        nav_buttons.extend(action_buttons);
        children.push(buttons(nav_buttons));
    } else {
        if !nav_buttons.is_empty() {
            children.push(buttons(nav_buttons));
        }
        for chunk in action_buttons.chunks(5) {
            children.push(buttons(chunk.to_vec()));
        }
    }

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT_MEMORY), children)])
        .allowed_mentions(no_pings())
}

/// Inline Components V2 2-step confirmation card for deleting a memory file or folder,
/// keeping a short preview of what will be deleted visible above the buttons.
fn render_delete_confirm_v2(
    folder: &Folder,
    path: &str,
    files: usize,
    guild: Option<u64>,
    user: u64,
    user_names: &HashMap<u64, String>,
) -> Draft {
    let token = encode_path_ref(path);
    let (ic, title) = friendly_label(path, guild, user, user_names);
    let own = own_area_for(guild, user);
    let confirm_label = if path == own {
        format!("Confirm Forget ({})", count(files, "file"))
    } else {
        format!("Confirm Delete ({})", count(files, "file"))
    };
    let preview = if let Some(content) = folder.get(path) {
        let snippet = shorten(content.trim(), 240);
        format!("\n\n```md\n{}\n```", fence_safe(&snippet))
    } else {
        let prefix = format!("{path}/");
        let mut names: Vec<&str> = folder
            .keys()
            .filter(|p| **p == path || p.starts_with(&prefix) || path == ROOT)
            .map(String::as_str)
            .take(5)
            .collect();
        names.sort_unstable();
        if names.is_empty() {
            String::new()
        } else {
            let mut list = names
                .iter()
                .map(|p| format!("- `{p}`"))
                .collect::<Vec<_>>()
                .join("\n");
            if files > names.len() {
                list.push_str(&format!("\n- …and {} more", files - names.len()));
            }
            format!("\n\n{list}")
        }
    };
    let row = buttons([
        button(
            format!("memory:bdel_yes:{token}"),
            confirm_label,
            ButtonStyle::Danger,
        )
        .emoji(emoji("🗑️")),
        button(
            format!("memory:bdel_no:{token}"),
            "Cancel",
            ButtonStyle::Secondary,
        ),
    ]);
    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(ACCENT_DANGER),
            vec![
                v2_text(format!(
                    "### ⚠️ Delete {ic} {title}?\nThis permanently removes **{}** under `{path}`.{preview}",
                    count(files, "file")
                )),
                v2_separator(),
                row,
            ],
        )])
        .allowed_mentions(no_pings())
}

/// Builds up to 25 friendly Select Menu options (top scopes first, then files),
/// paginating cleanly when there are more than 25 entries.
fn build_browser_options(
    folder: &Folder,
    active_path: &str,
    menu_page: usize,
    guild: Option<u64>,
    user: u64,
    user_names: &HashMap<u64, String>,
) -> (
    Vec<twilight_util::builder::message::SelectMenuOptionBuilder>,
    String,
) {
    let mut entries: Vec<(String, &'static str, String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let own = own_area_for(guild, user);
    let push_entry = |entries: &mut Vec<(String, &'static str, String, String)>,
                      seen: &mut std::collections::HashSet<String>,
                      path: String,
                      ic: &'static str,
                      label: String,
                      desc: String| {
        if seen.insert(path.clone()) {
            entries.push((path, ic, label, desc));
        }
    };

    if guild.is_some() {
        let own_files = matching_count(folder, &own);
        push_entry(
            &mut entries,
            &mut seen,
            own.clone(),
            "👤",
            "About you".to_string(),
            format!("Your personal notes ({})", count(own_files, "file")),
        );
        let server_path = format!("{ROOT}/server");
        let server_files = matching_count(folder, &server_path);
        if server_files > 0 {
            push_entry(
                &mut entries,
                &mut seen,
                server_path,
                "🏠",
                "Server notes".to_string(),
                format!("Shared server memory ({})", count(server_files, "file")),
            );
        }
        let vivy_path = format!("{ROOT}/vivy");
        let vivy_files = matching_count(folder, &vivy_path);
        if vivy_files > 0 {
            push_entry(
                &mut entries,
                &mut seen,
                vivy_path,
                "✨",
                "Vivy's notes".to_string(),
                format!("Vivy's self notes ({})", count(vivy_files, "file")),
            );
        }
        if !folder.is_empty() {
            push_entry(
                &mut entries,
                &mut seen,
                ROOT.to_string(),
                "📁",
                "Everything".to_string(),
                format!("All memory files ({})", count(folder.len(), "file")),
            );
        }
    } else if !folder.is_empty() {
        push_entry(
            &mut entries,
            &mut seen,
            ROOT.to_string(),
            "👤",
            "About you".to_string(),
            format!("All DM notes ({})", count(folder.len(), "file")),
        );
    }

    // Prioritize caller's own files, then server/vivy files, then any remaining files.
    let own_prefix = format!("{own}/");
    let mut paths: Vec<&String> = folder.keys().collect();
    paths.sort_by_key(|p| {
        let rank = if p.starts_with(&own_prefix) {
            0
        } else if p.starts_with("/memories/server/") {
            1
        } else if p.starts_with("/memories/vivy/") {
            2
        } else {
            3
        };
        (rank, (*p).as_str())
    });

    for p in paths {
        let (ic, label) = friendly_label(p, guild, user, user_names);
        push_entry(&mut entries, &mut seen, p.clone(), ic, label, p.clone());
    }

    let total = entries.len();
    if total <= 25 {
        let opts = entries
            .into_iter()
            .map(|(path, ic, label, desc)| {
                let value = encode_path_ref(&path);
                menu_option(shorten(&label, 100), value)
                    .emoji(emoji(ic))
                    .description(shorten(&desc, 100))
                    .default(path == active_path)
            })
            .collect();
        return (opts, "Browse a scope or file…".to_string());
    }

    // Paginate cleanly in slices of 23 so Prev/Next menu options always fit inside 25.
    const MENU_PAGE_SIZE: usize = 23;
    let total_pages = total.div_ceil(MENU_PAGE_SIZE);
    let page = menu_page.min(total_pages - 1);
    let start = page * MENU_PAGE_SIZE;
    let end = (start + MENU_PAGE_SIZE).min(total);
    let active_ref = encode_path_ref(active_path);

    let mut opts = Vec::with_capacity(25);
    if page > 0 {
        opts.push(
            menu_option(
                format!("Earlier files (page {}/{total_pages})", page),
                format!("__mpage:{}:{active_ref}", page - 1),
            )
            .emoji(emoji("⬅️"))
            .description("Show previous files in the menu"),
        );
    }
    for (path, ic, label, desc) in &entries[start..end] {
        let value = encode_path_ref(path);
        opts.push(
            menu_option(shorten(label, 100), value)
                .emoji(emoji(ic))
                .description(shorten(desc, 100))
                .default(path == active_path),
        );
    }
    if page + 1 < total_pages {
        opts.push(
            menu_option(
                format!("More files (page {}/{total_pages})", page + 2),
                format!("__mpage:{}:{active_ref}", page + 1),
            )
            .emoji(emoji("➡️"))
            .description(format!("{} more files available", total - end)),
        );
    }
    let placeholder = format!("Browse a scope or file ({}–{} of {total})…", start + 1, end);
    (opts, placeholder)
}

/// Human-friendly `(emoji, title)` for a memory path, resolving cached Discord display names.
fn friendly_label(
    path: &str,
    guild: Option<u64>,
    user: u64,
    user_names: &HashMap<u64, String>,
) -> (&'static str, String) {
    let own = own_area_for(guild, user);
    if path == own {
        return ("👤", "About you".to_string());
    }
    if path == ROOT {
        return ("📁", "Everything".to_string());
    }
    if path == "/memories/server" {
        return ("🏠", "Server notes".to_string());
    }
    if path == "/memories/vivy" {
        return ("✨", "Vivy's notes".to_string());
    }
    if let Some(rel) = path.strip_prefix(&format!("{own}/")) {
        return ("👤", format!("About you · {rel}"));
    }
    if let Some(rel) = path.strip_prefix("/memories/server/") {
        return ("🏠", format!("Server · {rel}"));
    }
    if let Some(rel) = path.strip_prefix("/memories/vivy/") {
        return ("✨", format!("Vivy · {rel}"));
    }
    if let Some(rest) = path.strip_prefix("/memories/users/") {
        if let Some((uid, rel)) = rest.split_once('/') {
            let who = uid
                .parse::<u64>()
                .ok()
                .and_then(|id| user_names.get(&id))
                .cloned()
                .unwrap_or_else(|| {
                    let chars: Vec<char> = uid.chars().collect();
                    if chars.len() > 4 {
                        let tail: String = chars[chars.len() - 4..].iter().collect();
                        format!("User …{tail}")
                    } else {
                        format!("User {uid}")
                    }
                });
            return ("👥", format!("{who} · {rel}"));
        }
        return ("👥", format!("User {rest}"));
    }
    let trimmed = path.strip_prefix("/memories/").unwrap_or(path);
    ("📄", trimmed.to_string())
}

/// Splits `text` into pages of at most `max_chars` characters, preferring newline breaks.
pub fn paginate_text(text: &str, max_chars: usize) -> Vec<String> {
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

fn matching_count(folder: &Folder, path: &str) -> usize {
    let prefix = format!("{path}/");
    folder
        .keys()
        .filter(|p| **p == path || p.starts_with(&prefix) || path == ROOT)
        .count()
}

fn own_area_for(guild: Option<u64>, user: u64) -> String {
    if guild.is_some() {
        format!("{ROOT}/users/{user}")
    } else {
        ROOT.to_string()
    }
}

fn is_vivy_protected_path(path: &str) -> bool {
    path == ROOT || path == "/memories/vivy" || path.starts_with("/memories/vivy/")
}

fn edit_permission_error(path: &str) -> &'static str {
    if is_vivy_protected_path(path) {
        "Only the bot owner can edit Vivy's own notes."
    } else {
        "You can only edit your own memory files (or any file as a bot admin)."
    }
}

fn delete_permission_error(path: &str) -> &'static str {
    if is_vivy_protected_path(path) {
        "Only the bot owner can delete Vivy's own notes or the entire memory root."
    } else {
        "You can only delete your own memory files (or any file as a bot admin)."
    }
}

fn can_edit_path(
    guild: Option<u64>,
    user: u64,
    is_admin: bool,
    is_owner: bool,
    path: &str,
) -> bool {
    if guild.is_some() && is_vivy_protected_path(path) {
        return is_owner;
    }
    if is_admin || is_owner {
        return true;
    }
    let area = own_area_for(guild, user);
    path == area || path.starts_with(&format!("{area}/"))
}

fn authorize_legacy_delete(
    guild: Option<u64>,
    user: u64,
    owner: u64,
    is_admin: bool,
    is_owner: bool,
    path: &str,
) -> std::result::Result<(), &'static str> {
    if user != owner {
        return Err("Only the person who asked can press this.");
    }
    if !is_admin {
        return Err("Only admins can delete other people's memory files.");
    }
    if !can_edit_path(guild, user, is_admin, is_owner, path) {
        return Err(delete_permission_error(path));
    }
    Ok(())
}

async fn load_in(bot: &BotCtx, guild: Option<u64>, user: u64) -> Result<Folder> {
    let scope = store::scope(guild, user);
    bot.db
        .read(move |conn| Ok(store::load(conn, &scope)?))
        .await
}

/// Deletes `path` (a file, or a folder with everything in it) from the memory of `guild`
/// (or the DM folder of `user`), as `user`. Returns how many files went.
async fn remove_in(bot: &BotCtx, guild: Option<u64>, user: u64, path: &str) -> Result<usize> {
    let scope = store::scope(guild, user);
    let target = path.to_string();
    let log_scope = scope.clone();
    let count = bot
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let before = store::load(&tx, &scope)?;
            let prefix = format!("{target}/");
            let after: Folder = before
                .iter()
                .filter(|(p, _)| **p != target && !p.starts_with(&prefix))
                .map(|(p, c)| (p.clone(), c.clone()))
                .collect();
            let count = store::save(&tx, &scope, &before, &after, user, Utc::now().timestamp())?;
            tx.commit()?;
            Ok(count)
        })
        .await?;
    if count > 0 {
        info!(scope = log_scope, "memory: {path} deleted with /memory");
    }
    Ok(count)
}

/// A file, or every file in a directory, each under its path as a heading.
fn dump(folder: &Folder, path: &str) -> String {
    let prefix = format!("{path}/");
    folder
        .iter()
        .filter(|(p, _)| *p == path || p.starts_with(&prefix) || path == ROOT)
        .map(|(p, content)| format!("# {p}\n{}", content.trim_end()))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Keeps a file's own ``` from ending the code block early.
fn fence_safe(text: &str) -> String {
    text.replace("```", "`\u{200b}``")
}

/// "/memories/users/1" → "1.md", "/memories/users/1/games.md" → "games.md"
fn file_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or("memory");
    if name.contains('.') {
        name.to_string()
    } else {
        format!("{name}.md")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_and_fences() {
        assert_eq!(file_name("/memories/users/1/games.md"), "games.md");
        assert_eq!(file_name("/memories/users/1"), "1.md");
        assert_eq!(fence_safe("a ``` b"), "a `\u{200b}`` b");
    }

    #[test]
    fn dumps_a_folder() {
        let folder: Folder = [
            ("/memories/users/1/about.md", "Cherry\n"),
            ("/memories/users/1/games.md", "likes chess"),
            ("/memories/users/10/about.md", "Bob"),
        ]
        .iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect();
        assert_eq!(
            dump(&folder, "/memories/users/1"),
            "# /memories/users/1/about.md\nCherry\n\n# /memories/users/1/games.md\nlikes chess"
        );
        assert_eq!(
            dump(&folder, "/memories/users/1/games.md"),
            "# /memories/users/1/games.md\nlikes chess"
        );
        assert_eq!(dump(&folder, "/memories").matches("# ").count(), 3);
        assert_eq!(dump(&folder, "/memories/users/2"), "");
    }

    #[test]
    fn paginate_text_splits_on_1800_char_chunks() {
        let long = (0..100)
            .map(|i| format!("Line {i:03}: {}", "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("\n");
        let pages = paginate_text(&long, PAGE_CHUNK_CHARS);
        assert!(pages.len() >= 3);
        for p in &pages {
            assert!(p.chars().count() <= PAGE_CHUNK_CHARS);
        }
    }

    #[test]
    fn browser_draft_uses_v2_friendly_labels_and_edit_permissions() {
        let folder: Folder = [
            ("/memories/users/42/about.md", "Cherry likes Rust"),
            ("/memories/server/culture.md", "Friendly guild"),
            ("/memories/vivy/mood.md", "mood: happy"),
        ]
        .iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect();

        // Own file: Edit + Download buttons shown.
        let own = render_browser_draft(
            &folder,
            "/memories/users/42/about.md",
            0,
            Some(10),
            42,
            false,
            false,
            None,
        );
        let json = serde_json::to_value(&own).unwrap();
        assert!(json.get("content").is_none());
        let children = json["components"][0]["components"].as_array().unwrap();
        let body = children[0]["content"].as_str().unwrap();
        assert!(body.contains("👤 About you · about.md"));
        assert!(body.contains("Cherry likes Rust"));

        let opts = children[2]["components"][0]["options"].as_array().unwrap();
        let opt_labels: Vec<&str> = opts.iter().map(|o| o["label"].as_str().unwrap()).collect();
        assert!(opt_labels.contains(&"About you"));
        assert!(opt_labels.contains(&"Server notes"));
        assert!(opt_labels.contains(&"Vivy's notes"));

        let btn_labels: Vec<&str> = children[3]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            btn_labels,
            ["Edit", "Add Note", "Delete", "Download .md", "Dashboard"]
        );

        // Own folder root offers "Forget Me" instead of generic "Delete".
        let own_root = render_browser_draft(
            &folder,
            "/memories/users/42",
            0,
            Some(10),
            42,
            false,
            false,
            None,
        );
        let rjson = serde_json::to_value(&own_root).unwrap();
        let rbtns: Vec<&str> = rjson["components"][0]["components"][3]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            rbtns,
            ["Add Note", "Forget Me", "Download .md", "Dashboard"]
        );

        // Non-admin viewing server file: no Edit or Delete button, only Download + Dashboard.
        let server_view = render_browser_draft(
            &folder,
            "/memories/server/culture.md",
            0,
            Some(10),
            42,
            false,
            false,
            None,
        );
        let sjson = serde_json::to_value(&server_view).unwrap();
        let sbtns: Vec<&str> = sjson["components"][0]["components"][3]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(sbtns, ["Download .md", "Dashboard"]);
    }

    #[test]
    fn delete_confirm_v2_shows_file_count() {
        let folder: Folder = [
            ("/memories/server/a.md", "a"),
            ("/memories/server/b.md", "b"),
            ("/memories/server/c.md", "c"),
        ]
        .iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect();
        let draft = render_delete_confirm_v2(
            &folder,
            "/memories/server",
            3,
            Some(10),
            42,
            &HashMap::new(),
        );
        let json = serde_json::to_value(&draft).unwrap();
        let body = json["components"][0]["components"][0]["content"]
            .as_str()
            .unwrap();
        assert!(body.contains("3 files"));
        assert!(body.contains("/memories/server/a.md"));
        let labels: Vec<&str> = json["components"][0]["components"][2]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["Confirm Delete (3 files)", "Cancel"]);
    }

    #[test]
    fn legacy_delok_blocks_non_owner_admin_from_vivy_protected_paths() {
        // Non-owner admin cannot delete Vivy's own notes or root in a guild.
        for protected in [ROOT, "/memories/vivy", "/memories/vivy/mood.md"] {
            assert_eq!(
                authorize_legacy_delete(Some(10), 42, 42, true, false, protected),
                Err(delete_permission_error(protected))
            );
            // Bot owner is allowed.
            assert!(authorize_legacy_delete(Some(10), 42, 42, true, true, protected).is_ok());
        }
        // Non-owner admin can still delete server and user notes.
        assert!(
            authorize_legacy_delete(Some(10), 42, 42, true, false, "/memories/server/culture.md")
                .is_ok()
        );
        // Non-admin user is rejected.
        assert!(
            authorize_legacy_delete(
                Some(10),
                42,
                42,
                false,
                false,
                "/memories/users/42/about.md"
            )
            .is_err()
        );
        // Different clicking user is rejected.
        assert!(
            authorize_legacy_delete(Some(10), 99, 42, true, true, "/memories/server/culture.md")
                .is_err()
        );
    }
}
