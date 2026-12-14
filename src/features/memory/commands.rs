//! `/memory show`, `/memory forget` and `/memory delete`. The answers are only visible to
//! the person who asked.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use chrono::Utc;
use tracing::info;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::message::component::{
    ButtonStyle, Component, Label, TextInput, TextInputStyle,
};

use super::folder::{self, Folder, ROOT};
use super::{recall, store};
use crate::core::interaction::{Choice, Typed, choice};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, ModalInteraction, Respond, Response, Result,
    user_error,
};
use crate::util::discord::{
    Draft, Modal, button, buttons, emoji, menu, menu_option, menu_row, no_pings, v2_container,
    v2_separator, v2_text,
};
use crate::util::{count, shorten};

/// Characters shown per page in the `/memory show` Components V2 browser.
const PAGE_CHUNK_CHARS: usize = 1800;
/// Maximum file length editable inside a Discord modal TextInput.
const MAX_MODAL_EDIT_CHARS: usize = 4000;
/// Accent color for the `/memory show` Components V2 card.
const ACCENT_MEMORY: u32 = 0x5865F2;
/// Maximum inline path length embedded directly in a custom_id before falling back to a token.
const MAX_INLINE_PATH_BYTES: usize = 64;

static PATH_TOKENS: LazyLock<Mutex<HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn encode_path_ref(path: &str) -> String {
    if path.len() <= MAX_INLINE_PATH_BYTES {
        path.to_string()
    } else {
        let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let mut map = PATH_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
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

#[derive(CommandModel, CreateCommand)]
#[command(name = "memory", desc = "See or wipe what Vivy remembers")]
pub enum MemoryCommand {
    #[command(name = "show")]
    Show(MemoryShow),
    #[command(name = "forget")]
    Forget(MemoryForget),
    #[command(name = "delete")]
    Delete(MemoryDelete),
}

pub fn memory() -> Command {
    Command::slash::<MemoryCommand>(|ctx| Box::pin(run(ctx)))
        .autocomplete(|ctx, typed| Box::pin(autocomplete(ctx, typed)))
}

/// Every answer is only visible to the person who asked.
async fn run(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    match ctx.parse::<MemoryCommand>()? {
        MemoryCommand::Show(args) => show(&ctx, args).await,
        MemoryCommand::Forget(args) => forget(&ctx, args).await,
        MemoryCommand::Delete(args) => delete(&ctx, args).await,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AutocompleteMode {
    None,
    Own,
    Any,
}

fn autocomplete_mode(subcommand: &str, is_admin: bool) -> AutocompleteMode {
    match subcommand {
        "forget" => AutocompleteMode::Own,
        "delete" if !is_admin => AutocompleteMode::None,
        _ => AutocompleteMode::Any,
    }
}

/// `forget` suggests only your own files; `delete` is admin-only; `show` suggests every file here.
async fn autocomplete(ctx: CommandCtx, typed: Typed) -> Result<Vec<Choice>> {
    match autocomplete_mode(&typed.subcommand, ctx.bot.is_admin(ctx.author_id())) {
        AutocompleteMode::None => Ok(Vec::new()),
        AutocompleteMode::Own => Ok(own_file(&ctx, &typed.value).await),
        AutocompleteMode::Any => Ok(any_file(&ctx, &typed.value).await),
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "show",
    desc = "Browse or edit memory files (default: what Vivy saved about you)"
)]
pub struct MemoryShow {
    /// A path like /memories/server/culture.md, or /memories for everything
    #[command(autocomplete = true)]
    path: Option<String>,
}

async fn show(ctx: &CommandCtx, args: MemoryShow) -> Result<()> {
    let user = ctx.author_id().get();
    let guild = ctx.guild_id().map(|g| g.get());
    let path = match args.path {
        Some(path) => folder::clean_path(&path).map_err(user_error)?,
        None => own_area_for(guild, user),
    };
    let folder = load_in(&ctx.bot, guild, user).await?;
    let is_admin = ctx.bot.is_admin(ctx.author_id());
    let draft = render_browser_draft(&folder, &path, 0, guild, user, is_admin, None);
    ctx.send(draft).await?;
    Ok(())
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "forget",
    desc = "Delete one of your memory files, or everything Vivy remembers about you here"
)]
pub struct MemoryForget {
    /// The file to delete (default: all of them)
    #[command(autocomplete = true)]
    file: Option<String>,
}

async fn forget(ctx: &CommandCtx, args: MemoryForget) -> Result<()> {
    let Some(file) = args.file else {
        // Nothing picked means everything: that's easy to do by accident on a phone, so it
        // asks first. The button does the deleting (see `on_component`).
        let area = own_area(ctx);
        let folder = load(ctx).await?;
        let files = matching_count(&folder, &area);
        if files == 0 {
            ctx.say("There was nothing to forget.").await?;
            return Ok(());
        }
        let user = ctx.author_id().get();
        let row = buttons([
            button(
                format!("memory:forget:{user}"),
                "Forget everything",
                ButtonStyle::Danger,
            ),
            button(
                format!("memory:keep:{user}"),
                "Cancel",
                ButtonStyle::Secondary,
            ),
        ]);
        ctx.send(
            Draft::new()
                .content(format!(
                    "This deletes all {} I saved about you here. Sure?",
                    count(files, "file")
                ))
                .components(vec![row]),
        )
        .await?;
        return Ok(());
    };
    let path = folder::clean_path(&file).map_err(user_error)?;
    if !is_own(ctx, &path) {
        return Err(user_error(
            "You can only forget your own files. Pick one from the list.",
        ));
    }
    let text = match remove(ctx, &path).await? {
        0 => "There was nothing to forget.".to_string(),
        _ => format!("Done. I've forgotten {path}."),
    };
    ctx.say(text).await?;
    Ok(())
}

/// The reply after everything about a person was forgotten.
const FORGOTTEN: &str = "Done. I've forgotten what I saved about you here. \
    Notes other people or the server's own files may still mention you; \
    an admin can remove those with /memory delete.";

#[derive(CommandModel, CreateCommand)]
#[command(name = "delete", desc = "Delete a memory file or folder (admins)")]
pub struct MemoryDelete {
    /// A path like /memories/users/123/games.md, or a folder
    #[command(autocomplete = true)]
    path: String,
}

async fn delete(ctx: &CommandCtx, args: MemoryDelete) -> Result<()> {
    if !ctx.bot.is_admin(ctx.author_id()) {
        return Err(user_error(
            "Only admins can use /memory delete. To remove your own notes, use /memory forget.",
        ));
    }
    let path = folder::clean_path(&args.path).map_err(user_error)?;
    let folder = load(ctx).await?;
    let files = matching_count(&folder, &path);
    if files == 0 {
        ctx.say(format!("There's nothing at {path}.")).await?;
        return Ok(());
    }
    let is_folder = !folder.contains_key(&path);
    if is_folder || files > 1 {
        let draft = build_delete_confirm_draft(ctx.author_id().get(), &path, files);
        ctx.send(draft).await?;
        return Ok(());
    }
    let removed = remove(ctx, &path).await?;
    let text = match removed {
        0 => format!("There's nothing at {path}."),
        1 => format!("Deleted {path}."),
        n => format!("Deleted {path} ({n} files)."),
    };
    ctx.say(text).await?;
    Ok(())
}

fn build_delete_confirm_draft(user_id: u64, path: &str, files: usize) -> Draft {
    let token = encode_path_ref(path);
    let label = format!("Confirm Delete ({})", count(files, "file"));
    let row = buttons([
        button(
            format!("memory:delok:{user_id}:{token}"),
            label,
            ButtonStyle::Danger,
        ),
        button(
            format!("memory:delno:{user_id}"),
            "Cancel",
            ButtonStyle::Secondary,
        ),
    ]);
    Draft::new()
        .content(format!(
            "⚠️ Delete **{path}** ({})? This removes all matching files from memory.",
            count(files, "file")
        ))
        .components(vec![row])
        .allowed_mentions(no_pings())
}

/// Handles all `/memory` buttons and select menus:
/// - `forget:<user>` / `keep:<user>`: `/memory forget` confirmation
/// - `delok:<user>:<path_ref>` / `delno:<user>`: admin `/memory delete` confirmation
/// - `bsel`: `/memory show` scope/file Select Menu
/// - `bpage:<page>:<path_ref>`: `/memory show` pagination
/// - `bedit:<path_ref>`: open `/memory show` Edit modal
/// - `bdl:<path_ref>`: download full `.md` attachment
pub async fn on_component(bot: &BotCtx, i: &ComponentInteraction, action: &str) -> Result<()> {
    let user = i.user.id.get();
    let guild = i.guild_id.map(|g| g.get());
    let is_admin = bot.is_admin(i.user.id);

    if action == "bsel" {
        let raw = i
            .values
            .first()
            .ok_or_else(|| user_error("Pick a file or folder first."))?;
        let path = decode_path_ref(raw)
            .ok_or_else(|| user_error("That menu expired. Run `/memory show` again."))?;
        let folder = load_in(bot, guild, user).await?;
        let draft = render_browser_draft(&folder, &path, 0, guild, user, is_admin, None);
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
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
            .ok_or_else(|| user_error("That button expired. Run `/memory show` again."))?;
        let folder = load_in(bot, guild, user).await?;
        let draft = render_browser_draft(&folder, &path, page, guild, user, is_admin, None);
        i.create_response(bot, Response::UpdateMessage(draft))
            .await?;
        return Ok(());
    }

    if let Some(path_ref) = action.strip_prefix("bedit:") {
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That button expired. Run `/memory show` again."))?;
        if !can_edit_path(guild, user, is_admin, &path) {
            return Err(user_error(
                "You can only edit your own memory files (or any file as a bot admin).",
            ));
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

    if let Some(path_ref) = action.strip_prefix("bdl:") {
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That button expired. Run `/memory show` again."))?;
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
        if !is_admin {
            return Err(user_error("Only admins can use /memory delete."));
        }
        let path = decode_path_ref(path_ref)
            .ok_or_else(|| user_error("That confirmation expired. Run `/memory delete` again."))?;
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

/// Handles the `/memory show` `✏️ Edit` modal submission (`edit:<path_ref>`).
pub async fn on_modal(bot: &BotCtx, m: &ModalInteraction, action: &str) -> Result<()> {
    let Some(path_ref) = action.strip_prefix("edit:") else {
        return Err(user_error("Unknown memory form."));
    };
    let path = decode_path_ref(path_ref)
        .ok_or_else(|| user_error("That form expired. Run `/memory show` again."))?;
    let user = m.user.id.get();
    let guild = m.guild_id.map(|g| g.get());
    let is_admin = bot.is_admin(m.user.id);

    if !can_edit_path(guild, user, is_admin, &path) {
        return Err(user_error(
            "You can only edit your own memory files (or any file as a bot admin).",
        ));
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
            "File content cannot be empty. Use `/memory forget` or `/memory delete` to remove a file.",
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
            let mut after = before.clone();
            after.insert(target, content_to_save);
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

    let note = if changed > 0 {
        "✏️ Saved changes."
    } else {
        "No changes made."
    };
    let draft = render_browser_draft(&fresh_folder, &path, 0, guild, user, is_admin, Some(note));
    m.create_response(bot, Response::UpdateMessage(draft))
        .await?;
    Ok(())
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

/// Renders the `/memory show` paginated Components V2 browser for `path` at `page`.
pub(crate) fn render_browser_draft(
    folder: &Folder,
    path: &str,
    page: usize,
    guild: Option<u64>,
    user: u64,
    is_admin: bool,
    note: Option<&str>,
) -> Draft {
    let is_single_file = folder.contains_key(path);
    let raw_text = if is_single_file {
        folder.get(path).cloned().unwrap_or_default()
    } else {
        dump(folder, path)
    };

    let (label_emoji, title) = friendly_label(path, guild, user);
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

    let body = if raw_text.is_empty() {
        if path == own_area_for(guild, user) {
            "I haven't saved anything about you here yet.".to_string()
        } else {
            format!("There's nothing at `{path}`.")
        }
    } else {
        let chunk = &chunks[page];
        format!("```md\n{}\n```", fence_safe(chunk))
    };

    let mut children = vec![v2_text(format!("{header}\n\n{body}"))];

    let options = build_browser_options(folder, path, guild, user);
    if !options.is_empty() {
        children.push(v2_separator());
        let select = menu("memory:bsel", options).placeholder("Browse a scope or file…");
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

    let mut action_buttons = Vec::new();
    if is_single_file && can_edit_path(guild, user, is_admin, path) {
        action_buttons.push(
            button(
                format!("memory:bedit:{path_ref}"),
                "✏️ Edit",
                ButtonStyle::Primary,
            )
            .disabled(raw_text.chars().count() > MAX_MODAL_EDIT_CHARS),
        );
    }
    if !raw_text.is_empty() {
        action_buttons.push(button(
            format!("memory:bdl:{path_ref}"),
            "📎 Download .md",
            ButtonStyle::Secondary,
        ));
    }

    // Pack into 1 row if <= 5 buttons total, otherwise 2 clean rows.
    if !nav_buttons.is_empty() && nav_buttons.len() + action_buttons.len() <= 5 {
        nav_buttons.extend(action_buttons);
        children.push(buttons(nav_buttons));
    } else {
        if !nav_buttons.is_empty() {
            children.push(buttons(nav_buttons));
        }
        if !action_buttons.is_empty() {
            children.push(buttons(action_buttons));
        }
    }

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT_MEMORY), children)])
        .allowed_mentions(no_pings())
}

/// Builds up to 25 friendly Select Menu options (top scopes first, then files).
fn build_browser_options(
    folder: &Folder,
    active_path: &str,
    guild: Option<u64>,
    user: u64,
) -> Vec<twilight_util::builder::message::SelectMenuOptionBuilder> {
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

    // Ensure active path itself is present if it isn't one of the scopes above.
    if !seen.contains(active_path) && folder.contains_key(active_path) {
        let (ic, label) = friendly_label(active_path, guild, user);
        push_entry(
            &mut entries,
            &mut seen,
            active_path.to_string(),
            ic,
            label,
            active_path.to_string(),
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
        if entries.len() >= 25 {
            break;
        }
        let (ic, label) = friendly_label(p, guild, user);
        push_entry(&mut entries, &mut seen, p.clone(), ic, label, p.clone());
    }

    entries
        .into_iter()
        .take(25)
        .map(|(path, ic, label, desc)| {
            let value = encode_path_ref(&path);
            menu_option(shorten(&label, 100), value)
                .emoji(emoji(ic))
                .description(shorten(&desc, 100))
                .default(path == active_path)
        })
        .collect()
}

/// Human-friendly `(emoji, title)` for a memory path, hiding raw user IDs where possible.
fn friendly_label(path: &str, guild: Option<u64>, user: u64) -> (&'static str, String) {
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
            let short_id = if uid.len() > 4 {
                format!("…{}", &uid[uid.len() - 4..])
            } else {
                uid.to_string()
            };
            return ("👥", format!("User {short_id} · {rel}"));
        }
        return ("👥", format!("User {rest}"));
    }
    let trimmed = path.strip_prefix("/memories/").unwrap_or(path);
    ("📄", trimmed.to_string())
}

/// Splits `text` into pages of at most `max_chars` characters, preferring newline breaks.
pub(crate) fn paginate_text(text: &str, max_chars: usize) -> Vec<String> {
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

fn can_edit_path(guild: Option<u64>, user: u64, is_admin: bool, path: &str) -> bool {
    if is_admin {
        return true;
    }
    let area = own_area_for(guild, user);
    path == area || path.starts_with(&format!("{area}/"))
}

/// `/memories/users/<your id>`
fn own_folder(ctx: &CommandCtx) -> String {
    format!("{ROOT}/users/{}", ctx.author_id())
}

/// What `/memory forget` may delete: your folder, or in DMs the whole private folder.
fn own_area(ctx: &CommandCtx) -> String {
    if ctx.guild_id().is_some() {
        own_folder(ctx)
    } else {
        ROOT.to_string()
    }
}

fn is_own(ctx: &CommandCtx, path: &str) -> bool {
    let area = own_area(ctx);
    path == area || path.starts_with(&format!("{area}/"))
}

/// Your own files that contain what you typed.
async fn own_file(ctx: &CommandCtx, partial: &str) -> Vec<Choice> {
    let area = own_area(ctx);
    suggest(ctx, partial, |path| path.starts_with(&format!("{area}/"))).await
}

/// Every file here that contains what you typed.
async fn any_file(ctx: &CommandCtx, partial: &str) -> Vec<Choice> {
    suggest(ctx, partial, |_| true).await
}

async fn suggest(ctx: &CommandCtx, partial: &str, keep: impl Fn(&str) -> bool) -> Vec<Choice> {
    let scope = scope(ctx);
    let files = ctx
        .bot
        .db
        .call(move |conn| Ok(store::list(conn, &scope)?))
        .await
        .unwrap_or_default();
    let partial = partial.to_lowercase();
    files
        .into_iter()
        .map(|(path, _)| path)
        // Discord allows 100 characters per choice.
        .filter(|path| path.len() <= 100 && keep(path) && path.to_lowercase().contains(&partial))
        .take(25)
        .map(|path| choice(path.clone(), path))
        .collect()
}

fn scope(ctx: &CommandCtx) -> String {
    store::scope(ctx.guild_id().map(|g| g.get()), ctx.author_id().get())
}

async fn load(ctx: &CommandCtx) -> Result<Folder> {
    load_in(
        &ctx.bot,
        ctx.guild_id().map(|g| g.get()),
        ctx.author_id().get(),
    )
    .await
}

async fn load_in(bot: &BotCtx, guild: Option<u64>, user: u64) -> Result<Folder> {
    let scope = store::scope(guild, user);
    bot.db
        .call(move |conn| Ok(store::load(conn, &scope)?))
        .await
}

/// Deletes a file, or everything under a directory, and logs it. Returns how many files.
async fn remove(ctx: &CommandCtx, path: &str) -> Result<usize> {
    let guild = ctx.guild_id().map(|g| g.get());
    remove_in(&ctx.bot, guild, ctx.author_id().get(), path).await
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
    fn delete_autocomplete_requires_admin() {
        assert_eq!(autocomplete_mode("delete", false), AutocompleteMode::None);
        assert_eq!(autocomplete_mode("delete", true), AutocompleteMode::Any);
        assert_eq!(autocomplete_mode("forget", false), AutocompleteMode::Own);
        assert_eq!(autocomplete_mode("forget", true), AutocompleteMode::Own);
        assert_eq!(autocomplete_mode("show", false), AutocompleteMode::Any);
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
        assert_eq!(btn_labels, ["✏️ Edit", "📎 Download .md"]);

        // Non-admin viewing server file: no Edit button, only Download .md.
        let server_view = render_browser_draft(
            &folder,
            "/memories/server/culture.md",
            0,
            Some(10),
            42,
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
        assert_eq!(sbtns, ["📎 Download .md"]);
    }

    #[test]
    fn delete_confirm_draft_shows_file_count() {
        let draft = build_delete_confirm_draft(42, "/memories/server", 3);
        let json = serde_json::to_value(&draft).unwrap();
        assert!(json["content"].as_str().unwrap().contains("3 files"));
        let labels: Vec<&str> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["Confirm Delete (3 files)", "Cancel"]);
    }
}
