//! `edit_message`: lets Vivy edit, delete, or redo (regenerate) one of her own earlier
//! chat replies when the person who prompted that reply asks her to — for example to wrap
//! spoilers in `||...||`, spoiler attached images/files (`SPOILER_` prefix), hide link
//! preview embeds, fix a typo, delete an unwanted reply, or redo an answer from scratch
//! (optionally with guidance like "make it shorter").
//!
//! Security and integrity rules:
//! - Only acts on Vivy's own recorded chat replies (`chat_turns` / `chat_messages`), never
//!   another user's message, a chime-in, or another feature's message (like a wheel status
//!   card or poll). `edit` also refuses voice messages and Components V2 cards (`delete`
//!   and `redo` handle voice messages the same way ❌ and 🔁 do).
//! - Strictly authorized to the person who prompted that reply (`question.author_id ==
//!   asker.user`), matching ❌ delete and 🔁 regenerate.
//! - Linked messages must pass guild matching and `tools::why_not_readable` (same server /
//!   same DM, chat enabled in the target channel) before any database or Discord lookup.
//! - Edits always send `AllowedMentions::default()` (`no_pings`) so editing can never
//!   trigger unexpected pings, and sync `chat_turns` text while clearing stale
//!   `continuation_id` / `native_json`.
//! - `delete` and `redo` claim the target question/messages through `Chat`'s running
//!   registry (preventing races with ❌ / 🔁), and `redo` sets a task-local guard so a
//!   regenerated answer cannot recursively trigger another `redo`.
//!
//! Chime-ins and routines never get this tool.

use rusqlite::Connection;
use serde_json::{Value, json};
use tracing::{info, warn};
use twilight_model::channel::message::MessageFlags;

use super::tools::{message_link, parse_link, why_not_readable};
use super::{Chat, FoundAnswer, emoji, store};
use crate::ai::{Role, ToolDef};
use crate::core::{Asker, BotCtx, Result, user_error};
use crate::util::discord::{
    AttachmentId, ChannelId, Draft, Message, MessageId, get_message, no_pings,
};
use crate::util::media;

pub const TOOL: &str = "edit_message";

/// Discord's maximum character count for a standard message's text content.
const MAX_CONTENT_CHARS: usize = 2000;
/// Maximum character count for optional `redo` guidance instructions.
const MAX_INSTRUCTIONS_CHARS: usize = 1000;
/// Maximum size of one attachment re-uploaded to add the `SPOILER_` prefix (10 MiB).
const MAX_SPOILER_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Maximum combined size of attachments re-uploaded in one edit call (25 MiB).
const MAX_SPOILER_TOTAL_BYTES: usize = 25 * 1024 * 1024;
const SPOILER_PREFIX: &str = "SPOILER_";

const NOT_OWN_REQUESTER: &str =
    "Only the person who prompted that message can ask me to edit, delete, or redo it.";
const NOT_EDITABLE_REPLY: &str = "I can only edit, delete, or redo my own chat replies, and only when the person who prompted that reply asks me to.";

tokio::task_local! {
    /// True while running inside a `redo` triggered by `edit_message`, preventing recursive
    /// redo loops.
    static IN_REDO: bool;
}

pub fn def() -> ToolDef {
    ToolDef {
        name: TOOL,
        description: "Edits, deletes, or redoes (regenerates) one of your own earlier chat replies, ONLY when the person who prompted that reply asks you to. Use `action: \"edit\"` (default) to update text in place (e.g. wrap spoilers in ||...||, fix a typo, trim), set `spoiler_attachments: true` to mark attached images/files as spoilers, and/or set `suppress_embeds: true` to hide link previews. Use `action: \"delete\"` to delete the reply (all its messages). Use `action: \"redo\"` to rewrite/regenerate the reply in place from the original prompt (optionally with `instructions` like \"make it shorter and spoiler the ending\"). By default targets the reply being replied to, or your most recent reply to the asker in this channel; pass `link` for a specific message in this server (or this DM). Only the person who prompted the message may ask you to edit, delete, or redo it — never touch a message prompted by someone else.",
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["edit", "delete", "redo"],
                    "description": "What to do: \"edit\" (default, update text/spoilers/embeds in place), \"delete\" (delete the reply), or \"redo\" (regenerate the reply in place, like 🔁)."
                },
                "link": {
                    "type": "string",
                    "description": "Discord message link to one of your own messages in this server (or this DM). Optional; defaults to the reply being replied to, or your latest reply to the asker in this channel."
                },
                "content": {
                    "type": "string",
                    "description": "For action \"edit\": replacement message text (Discord markdown, at most 2000 characters; mentions never ping). Omit to leave text unchanged."
                },
                "spoiler_attachments": {
                    "type": "boolean",
                    "description": "For action \"edit\": true marks any unspoilered attachments on the message as spoilers (SPOILER_ filename prefix). Default false."
                },
                "suppress_embeds": {
                    "type": "boolean",
                    "description": "For action \"edit\": true suppresses link preview embeds on the message. Default false."
                },
                "instructions": {
                    "type": "string",
                    "description": "For action \"redo\": optional guidance from the requester on how to redo the reply (e.g. \"make it funnier\" or \"keep it under 3 sentences\"), at most 1000 characters."
                }
            },
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditAction {
    Edit,
    Delete,
    Redo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditRequest {
    action: EditAction,
    link: Option<String>,
    content: Option<String>,
    spoiler_attachments: bool,
    suppress_embeds: bool,
    instructions: Option<String>,
}

fn parse_request(args: &Value) -> std::result::Result<EditRequest, String> {
    let action = match args.get("action") {
        None | Some(Value::Null) => EditAction::Edit,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" | "edit" => EditAction::Edit,
            "delete" => EditAction::Delete,
            "redo" => EditAction::Redo,
            other => {
                return Err(format!(
                    "`action` must be \"edit\", \"delete\", or \"redo\" (got \"{other}\")."
                ));
            }
        },
        Some(_) => return Err("`action` must be \"edit\", \"delete\", or \"redo\".".to_string()),
    };

    let link = match args.get("link") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err("`link` must be a Discord message link string.".to_string()),
    };

    let content = match args.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let count = s.chars().count();
            if count > MAX_CONTENT_CHARS {
                return Err(format!(
                    "Edited message is {count} characters; Discord's limit is {MAX_CONTENT_CHARS}. Shorten it and try again."
                ));
            }
            Some(s.clone())
        }
        Some(_) => return Err("`content` must be a string.".to_string()),
    };

    let instructions = match args.get("instructions") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                let count = trimmed.chars().count();
                if count > MAX_INSTRUCTIONS_CHARS {
                    return Err(format!(
                        "`instructions` is {count} characters; keep it under {MAX_INSTRUCTIONS_CHARS}."
                    ));
                }
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err("`instructions` must be a string.".to_string()),
    };

    let spoiler_attachments = args
        .get("spoiler_attachments")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let suppress_embeds = args
        .get("suppress_embeds")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if action == EditAction::Edit {
        if instructions.is_some() && content.is_none() && !spoiler_attachments && !suppress_embeds {
            return Err(
                "`instructions` is for `action: \"redo\"`; for `action: \"edit\"`, provide `content`, `spoiler_attachments: true`, or `suppress_embeds: true`."
                    .to_string(),
            );
        }
        if content.is_none() && !spoiler_attachments && !suppress_embeds {
            return Err(
                "Provide at least one change: `content`, `spoiler_attachments: true`, or `suppress_embeds: true` (or set `action` to \"delete\" or \"redo\")."
                    .to_string(),
            );
        }
    }

    Ok(EditRequest {
        action,
        link,
        content,
        spoiler_attachments,
        suppress_embeds,
        instructions,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthorizedTarget {
    channel: ChannelId,
    message_id: MessageId,
    turn_id: i64,
    question_id: i64,
    question_messages: Vec<MessageId>,
    answer_messages: Vec<MessageId>,
}

impl AuthorizedTarget {
    fn single_message(&self) -> bool {
        self.answer_messages.len() <= 1
    }

    fn into_found(self) -> FoundAnswer {
        FoundAnswer {
            question_id: self.question_id,
            question_messages: self.question_messages,
            answer_messages: self.answer_messages,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DbResolution {
    Exact(AuthorizedTarget),
    /// The asker replied to a multi-message answer without supplying `link` for an `edit`;
    /// inspect the live Discord `reference.message_id` to see which part they replied to.
    MultiReplied {
        channel: ChannelId,
        turn_id: i64,
        question_id: i64,
        question_messages: Vec<MessageId>,
        answer_messages: Vec<MessageId>,
    },
    /// A multi-message answer was found without a specific message reference for an `edit`.
    Ambiguous {
        channel: ChannelId,
        messages: Vec<MessageId>,
    },
}

fn load_target(
    conn: &Connection,
    channel_id: u64,
    turn_id: i64,
    question_id: i64,
    chosen_message: Option<u64>,
    whole_turn: bool,
    from_reply: bool,
) -> std::result::Result<DbResolution, String> {
    let answer_messages: Vec<MessageId> = store::messages_of(conn, turn_id)
        .map_err(|err| format!("Couldn't look up that reply's messages: {err:#}"))?
        .into_iter()
        .map(MessageId::new)
        .collect();
    if answer_messages.is_empty() {
        return Err(NOT_EDITABLE_REPLY.to_string());
    }
    let question_messages: Vec<MessageId> = store::messages_of(conn, question_id)
        .map_err(|err| format!("Couldn't look up the original prompt's messages: {err:#}"))?
        .into_iter()
        .map(MessageId::new)
        .collect();
    let channel = ChannelId::new(channel_id);

    if let Some(msg_id) = chosen_message {
        return Ok(DbResolution::Exact(AuthorizedTarget {
            channel,
            message_id: MessageId::new(msg_id),
            turn_id,
            question_id,
            question_messages,
            answer_messages,
        }));
    }

    if whole_turn || answer_messages.len() == 1 {
        let message_id = answer_messages[0];
        return Ok(DbResolution::Exact(AuthorizedTarget {
            channel,
            message_id,
            turn_id,
            question_id,
            question_messages,
            answer_messages,
        }));
    }

    if from_reply {
        Ok(DbResolution::MultiReplied {
            channel,
            turn_id,
            question_id,
            question_messages,
            answer_messages,
        })
    } else {
        Ok(DbResolution::Ambiguous {
            channel,
            messages: answer_messages,
        })
    }
}

/// Checks that `message_id` in `channel_id` is a recorded assistant turn by `bot_id`
/// prompted by `asker_user`.
fn authorize_message_in_db(
    conn: &Connection,
    bot_id: u64,
    asker_user: u64,
    channel_id: u64,
    message_id: u64,
) -> std::result::Result<AuthorizedTarget, String> {
    let answer = store::turn_for_message(conn, message_id)
        .map_err(|err| format!("Couldn't look up that message: {err:#}"))?
        .ok_or_else(|| NOT_EDITABLE_REPLY.to_string())?;
    if answer.role != Role::Assistant
        || answer.author_id != bot_id
        || answer.channel_id != channel_id
    {
        return Err(NOT_EDITABLE_REPLY.to_string());
    }
    let Some(parent_id) = answer.parent_id else {
        return Err(NOT_EDITABLE_REPLY.to_string());
    };
    let question = store::get_turn(conn, parent_id)
        .map_err(|err| format!("Couldn't look up who prompted that message: {err:#}"))?
        .ok_or_else(|| NOT_EDITABLE_REPLY.to_string())?;
    if question.author_id != asker_user {
        return Err(NOT_OWN_REQUESTER.to_string());
    }
    match load_target(
        conn,
        channel_id,
        answer.id,
        question.id,
        Some(message_id),
        true,
        false,
    )? {
        DbResolution::Exact(target) => Ok(target),
        _ => unreachable!("chosen_message always resolves to Exact"),
    }
}

/// Resolves the default target (when `link` is omitted) from `chat_turns`.
///
/// 1. If the asker's message replies to an assistant turn, strictly targets that turn and
///    refuses if someone else prompted it (never silently falling back to an older reply).
/// 2. If the asker's message replies to a user turn, checks ownership and targets Vivy's
///    newest answer to that question turn.
/// 3. If the asker's message is not a reply, falls back to Vivy's most recent answer to
///    `asker_user` in `channel_id`.
///
/// When `whole_turn` is true (`delete` / `redo`), multi-message answers resolve cleanly
/// without requiring a specific chunk link.
fn resolve_default_in_db(
    conn: &Connection,
    bot_id: u64,
    asker_user: u64,
    channel_id: u64,
    asker_message: u64,
    whole_turn: bool,
) -> std::result::Result<DbResolution, String> {
    let current = store::turn_for_message(conn, asker_message)
        .map_err(|err| format!("Couldn't look up this conversation: {err:#}"))?;

    if let Some(parent_id) = current.and_then(|t| t.parent_id) {
        let parent = store::get_turn(conn, parent_id)
            .map_err(|err| format!("Couldn't look up the replied-to message: {err:#}"))?
            .ok_or_else(|| NOT_EDITABLE_REPLY.to_string())?;

        match parent.role {
            Role::Assistant => {
                if parent.author_id != bot_id || parent.channel_id != channel_id {
                    return Err(NOT_EDITABLE_REPLY.to_string());
                }
                let Some(prompt_id) = parent.parent_id else {
                    return Err(NOT_EDITABLE_REPLY.to_string());
                };
                let prompt = store::get_turn(conn, prompt_id)
                    .map_err(|err| format!("Couldn't check who prompted that message: {err:#}"))?
                    .ok_or_else(|| NOT_EDITABLE_REPLY.to_string())?;
                if prompt.author_id != asker_user {
                    return Err(NOT_OWN_REQUESTER.to_string());
                }
                return load_target(
                    conn, channel_id, parent.id, prompt.id, None, whole_turn, true,
                );
            }
            Role::User => {
                if parent.author_id != asker_user {
                    return Err(NOT_OWN_REQUESTER.to_string());
                }
                let Some(answer) = store::answer_to(conn, parent.id)
                    .map_err(|err| format!("Couldn't look up my reply to that message: {err:#}"))?
                else {
                    return Err("I don't have a saved reply to that message.".to_string());
                };
                if answer.author_id != bot_id || answer.channel_id != channel_id {
                    return Err(NOT_EDITABLE_REPLY.to_string());
                }
                return load_target(
                    conn, channel_id, answer.id, parent.id, None, whole_turn, false,
                );
            }
        }
    }

    // Standalone mention without replying: fall back to Vivy's latest reply to this user here.
    let Some((answer, _)) = store::latest_answer_for_user(conn, channel_id, asker_user, bot_id)
        .map_err(|err| format!("Couldn't look up your recent replies here: {err:#}"))?
    else {
        return Err(
            "I couldn't find a recent reply of mine to you in this channel. Reply to the message you want changed or include its link."
                .to_string(),
        );
    };
    let Some(prompt_id) = answer.parent_id else {
        return Err(NOT_EDITABLE_REPLY.to_string());
    };
    load_target(
        conn, channel_id, answer.id, prompt_id, None, whole_turn, false,
    )
}

fn format_ambiguous_links(
    guild: Option<crate::util::discord::GuildId>,
    channel: ChannelId,
    messages: &[MessageId],
) -> String {
    let list = messages
        .iter()
        .enumerate()
        .map(|(i, &id)| format!("{}. {}", i + 1, message_link(guild, channel, id)))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "That reply spans {} messages — pass `link` for the specific message to edit:\n{list}",
        messages.len()
    )
}

fn spoiler_filename(name: &str) -> String {
    if name.starts_with(SPOILER_PREFIX) {
        name.to_string()
    } else {
        format!("{SPOILER_PREFIX}{name}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveValidation {
    /// Attachment IDs that already have a `SPOILER_` prefix and will be kept as-is.
    keep_spoilered_ids: Vec<AttachmentId>,
    /// Indices into `live.attachments` that need to be re-uploaded with `SPOILER_`.
    to_spoiler_indices: Vec<usize>,
    /// True if `suppress_embeds` was requested and wasn't already set on the message.
    apply_suppress_embeds: bool,
    /// Optional informational note if a secondary flag was a no-op alongside another edit.
    note: Option<String>,
}

fn validate_live_message(
    live: &Message,
    bot_id: u64,
    content: Option<&str>,
    spoiler_attachments: bool,
    suppress_embeds: bool,
) -> std::result::Result<LiveValidation, String> {
    if live.author.id.get() != bot_id {
        return Err("I can only edit my own messages.".to_string());
    }
    let flags = live.flags.unwrap_or_else(MessageFlags::empty);
    if flags.contains(MessageFlags::IS_VOICE_MESSAGE) {
        return Err(
            "I can't edit a voice message's text (use `action: \"delete\"` or `action: \"redo\"` instead)."
                .to_string(),
        );
    }
    if flags.contains(MessageFlags::IS_COMPONENTS_V2) {
        return Err("I can't edit that interactive card message.".to_string());
    }

    let apply_suppress_embeds = suppress_embeds && !flags.contains(MessageFlags::SUPPRESS_EMBEDS);

    let mut keep_spoilered_ids = Vec::new();
    let mut to_spoiler_indices = Vec::new();
    let mut note = None;
    if spoiler_attachments {
        if live.attachments.is_empty() {
            if content.is_none() && !apply_suppress_embeds {
                return Err("That message has no attachments to spoiler.".to_string());
            }
            note = Some("no attachments to spoiler".to_string());
        } else {
            let mut total_bytes: usize = 0;
            for (idx, att) in live.attachments.iter().enumerate() {
                if att.filename.starts_with(SPOILER_PREFIX) {
                    keep_spoilered_ids.push(att.id);
                } else {
                    let size = att.size as usize;
                    if size > MAX_SPOILER_ATTACHMENT_BYTES {
                        return Err(format!(
                            "Attachment `{}` is too large ({} MB) to re-upload as a spoiler (limit {} MB).",
                            att.filename,
                            size / (1024 * 1024),
                            MAX_SPOILER_ATTACHMENT_BYTES / (1024 * 1024)
                        ));
                    }
                    total_bytes = total_bytes.saturating_add(size);
                    if total_bytes > MAX_SPOILER_TOTAL_BYTES {
                        return Err(format!(
                            "Attachments on that message total over {} MB to re-upload as spoilers.",
                            MAX_SPOILER_TOTAL_BYTES / (1024 * 1024)
                        ));
                    }
                    to_spoiler_indices.push(idx);
                }
            }
            if to_spoiler_indices.is_empty() {
                if content.is_none() && !apply_suppress_embeds {
                    return Err(
                        "All attachments on that message are already spoilered.".to_string()
                    );
                }
                note = Some("attachments were already spoilered".to_string());
            }
        }
    }

    if let Some(new_text) = content
        && new_text.trim().is_empty()
    {
        let has_attachments = !live.attachments.is_empty();
        let has_visible_embeds = !live.embeds.is_empty()
            && !(suppress_embeds || flags.contains(MessageFlags::SUPPRESS_EMBEDS));
        if !has_attachments && !has_visible_embeds {
            return Err("A Discord message can't be empty unless it has attachments.".to_string());
        }
    }

    if content.is_none() && to_spoiler_indices.is_empty() && !apply_suppress_embeds {
        return Err("Embeds on that message are already suppressed.".to_string());
    }

    Ok(LiveValidation {
        keep_spoilered_ids,
        to_spoiler_indices,
        apply_suppress_embeds,
        note,
    })
}

async fn resolve_target(
    ctx: &BotCtx,
    asker: &Asker,
    link: Option<&str>,
    whole_turn: bool,
) -> Result<AuthorizedTarget> {
    let bot_id = ctx.bot_id.get();
    let asker_user = asker.user.get();

    match link {
        Some(link) => {
            let (guild, channel_raw, message_raw) =
                parse_link(link).ok_or_else(|| user_error("That isn't a Discord message link."))?;
            let channel = ChannelId::new(channel_raw);
            if guild != asker.guild.map(|g| g.get()) {
                return Err(user_error(match asker.guild {
                    Some(_) => "That message link is for another server or a DM.".to_string(),
                    None => "In a DM I can only touch messages in this DM.".to_string(),
                }));
            }
            if let Some(why) = why_not_readable(ctx, asker, guild, channel).await? {
                info!(%channel, "not modifying a linked message: {why}");
                return Err(user_error(why));
            }
            ctx.db
                .read(move |conn| {
                    Ok(authorize_message_in_db(
                        conn,
                        bot_id,
                        asker_user,
                        channel_raw,
                        message_raw,
                    ))
                })
                .await?
                .map_err(user_error)
        }
        None => {
            let channel_raw = asker.channel.get();
            let asker_msg_raw = asker.message.get();
            let resolution = ctx
                .db
                .read(move |conn| {
                    Ok(resolve_default_in_db(
                        conn,
                        bot_id,
                        asker_user,
                        channel_raw,
                        asker_msg_raw,
                        whole_turn,
                    ))
                })
                .await?
                .map_err(user_error)?;

            match resolution {
                DbResolution::Exact(t) => Ok(t),
                DbResolution::Ambiguous { channel, messages } => Err(user_error(
                    format_ambiguous_links(asker.guild, channel, &messages),
                )),
                DbResolution::MultiReplied {
                    channel,
                    turn_id,
                    question_id,
                    question_messages,
                    answer_messages,
                } => {
                    let referenced = get_message(&ctx.http, asker.channel, asker.message)
                        .await
                        .ok()
                        .and_then(|m| m.reference.and_then(|r| r.message_id));
                    match referenced.filter(|id| answer_messages.contains(id)) {
                        Some(message_id) => Ok(AuthorizedTarget {
                            channel,
                            message_id,
                            turn_id,
                            question_id,
                            question_messages,
                            answer_messages,
                        }),
                        None => Err(user_error(format_ambiguous_links(
                            asker.guild,
                            channel,
                            &answer_messages,
                        ))),
                    }
                }
            }
        }
    }
}

pub(super) async fn run(chat: &Chat, ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let req = parse_request(args).map_err(user_error)?;
    let whole_turn = matches!(req.action, EditAction::Delete | EditAction::Redo);

    if req.action == EditAction::Redo && IN_REDO.try_with(|&v| v).unwrap_or(false) {
        return Err(user_error(
            "I'm already redoing a reply — write the replacement answer directly instead of calling redo again.",
        ));
    }

    let target = resolve_target(ctx, asker, req.link.as_deref(), whole_turn).await?;

    match req.action {
        EditAction::Edit => run_edit(chat, ctx, asker, &req, target).await,
        EditAction::Delete => run_delete(chat, ctx, asker, target).await,
        EditAction::Redo => {
            IN_REDO
                .scope(true, run_redo(chat, ctx, asker, req.instructions, target))
                .await
        }
    }
}

async fn run_edit(
    chat: &Chat,
    ctx: &BotCtx,
    asker: &Asker,
    req: &EditRequest,
    target: AuthorizedTarget,
) -> Result<String> {
    let bot_id = ctx.bot_id.get();

    // Expand server custom emoji codes (e.g. :pog: -> <:pog:123>) before checking length.
    let expanded_content = match req.content.as_deref() {
        Some(raw) => {
            let codes = emoji::codes(ctx, asker.guild);
            let expanded = emoji::with_codes(raw, &codes);
            let count = expanded.chars().count();
            if count > MAX_CONTENT_CHARS {
                return Err(user_error(format!(
                    "Edited message is {count} characters (after expanding server emoji); Discord's limit is {MAX_CONTENT_CHARS}. Shorten it and try again."
                )));
            }
            Some(expanded)
        }
        None => None,
    };

    if chat.is_running(target.message_id) {
        return Err(user_error(
            "That message is currently being updated or deleted — wait a moment and try again.",
        ));
    }

    let live = get_message(&ctx.http, target.channel, target.message_id)
        .await
        .map_err(|err| {
            warn!(
                channel = %target.channel,
                message = %target.message_id,
                "couldn't load own message before editing: {err:#}"
            );
            user_error("I couldn't load that message — it may have been deleted.")
        })?;

    let validated = validate_live_message(
        &live,
        bot_id,
        expanded_content.as_deref(),
        req.spoiler_attachments,
        req.suppress_embeds,
    )
    .map_err(user_error)?;

    let mut draft = Draft::new().allowed_mentions(no_pings());
    if let Some(ref text) = expanded_content {
        draft = draft.content(text.clone());
    }
    if validated.apply_suppress_embeds {
        let flags = live.flags.unwrap_or_else(MessageFlags::empty) | MessageFlags::SUPPRESS_EMBEDS;
        draft = draft.flags(flags);
    }

    let mut spoilered_count = 0usize;
    if !validated.to_spoiler_indices.is_empty() {
        let mut downloaded = Vec::with_capacity(validated.to_spoiler_indices.len());
        for &idx in &validated.to_spoiler_indices {
            let att = &live.attachments[idx];
            let bytes = media::download(&att.url, MAX_SPOILER_ATTACHMENT_BYTES)
                .await
                .map_err(|err| {
                    warn!(filename = %att.filename, "couldn't download attachment to spoiler: {err:#}");
                    user_error(format!(
                        "I couldn't download attachment `{}` to mark it as a spoiler.",
                        att.filename
                    ))
                })?;
            downloaded.push((spoiler_filename(&att.filename), bytes));
        }
        draft.keep_files = Some(validated.keep_spoilered_ids);
        spoilered_count = downloaded.len();
        for (filename, bytes) in downloaded {
            draft = draft.file(filename, bytes);
        }
    }

    draft
        .edit(&ctx.http, target.channel, target.message_id)
        .await
        .map_err(|err| {
            warn!(
                channel = %target.channel,
                message = %target.message_id,
                "failed to edit own message: {err:#}"
            );
            user_error(format!("Discord didn't accept the edit: {err:#}"))
        })?;

    if let Some(new_text) = expanded_content {
        let turn_id = target.turn_id;
        let old_chunk = live.content.clone();
        let single_message = target.single_message();
        if let Err(err) = ctx
            .db
            .call(move |conn| {
                store::update_turn_text(conn, turn_id, &old_chunk, &new_text, single_message)?;
                Ok(())
            })
            .await
        {
            warn!(
                turn_id,
                "edited Discord message but couldn't sync chat_turns: {err:#}"
            );
        }
    }

    let mut summary = Vec::new();
    if req.content.is_some() {
        summary.push("updated text".to_string());
    }
    if spoilered_count > 0 {
        summary.push(format!(
            "spoilered {} attachment{}",
            spoilered_count,
            if spoilered_count == 1 { "" } else { "s" }
        ));
    }
    if validated.apply_suppress_embeds {
        summary.push("suppressed link previews".to_string());
    }
    if let Some(note) = validated.note {
        summary.push(note);
    }

    info!(
        channel = %target.channel,
        message = %target.message_id,
        by = %asker.user,
        actions = %summary.join(", "),
        "edited own chat message on requester's behalf"
    );

    let link = message_link(asker.guild, target.channel, target.message_id);
    Ok(format!(
        "Edited my message ({}): {link}",
        summary.join(", ")
    ))
}

async fn run_delete(
    chat: &Chat,
    ctx: &BotCtx,
    asker: &Asker,
    target: AuthorizedTarget,
) -> Result<String> {
    let channel = target.channel;
    let found = target.into_found();
    let total = found.answer_messages.len();
    let deleted = chat
        .delete_answer(ctx, channel, asker.user, found)
        .await
        .map_err(|err| user_error(format!("{err:#}")))?;

    info!(
        %channel,
        by = %asker.user,
        deleted,
        total,
        "deleted own chat reply on requester's behalf"
    );

    if deleted == 1 {
        Ok("Deleted my message.".to_string())
    } else {
        Ok(format!("Deleted my reply ({deleted} messages)."))
    }
}

async fn run_redo(
    chat: &Chat,
    ctx: &BotCtx,
    asker: &Asker,
    instructions: Option<String>,
    target: AuthorizedTarget,
) -> Result<String> {
    let channel = target.channel;
    let found = target.into_found();
    let ids = chat
        .redo_answer(ctx, asker.guild, channel, asker.user, found, instructions)
        .await?;

    info!(
        %channel,
        by = %asker.user,
        messages = ids.len(),
        "redid own chat reply on requester's behalf"
    );

    match ids.as_slice() {
        [] => Ok("Redid my reply.".to_string()),
        [only] => Ok(format!(
            "Redid my reply: {}",
            message_link(asker.guild, channel, *only)
        )),
        many => Ok(format!(
            "Redid my reply ({} messages): {}",
            many.len(),
            message_link(asker.guild, channel, many[0])
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;
    use crate::features::chat::store::{MIGRATIONS, NewTurn, StoredPart, Written};
    use crate::util::discord::test_message;
    use twilight_model::channel::Attachment;
    use twilight_model::id::Id;

    const BOT: u64 = 999;
    const ALICE: u64 = 10;
    const BOB: u64 = 20;
    const CH: u64 = 500;
    const OTHER_CH: u64 = 600;

    fn add_user_turn(
        conn: &mut Connection,
        parent_id: Option<i64>,
        author_id: u64,
        channel_id: u64,
        text: &str,
        msg_id: u64,
    ) -> i64 {
        store::add_turn(
            conn,
            &NewTurn {
                parent_id,
                role: Role::User,
                author_id,
                channel_id,
                parts: vec![StoredPart::Text { text: text.into() }],
                written: None,
                started_at: None,
                error: None,
                created_at: 100,
            },
            &[msg_id],
        )
        .unwrap()
    }

    fn add_bot_turn(
        conn: &mut Connection,
        parent_id: Option<i64>,
        channel_id: u64,
        text: &str,
        msg_ids: &[u64],
    ) -> i64 {
        store::add_turn(
            conn,
            &NewTurn {
                parent_id,
                role: Role::Assistant,
                author_id: BOT,
                channel_id,
                parts: vec![StoredPart::Text { text: text.into() }],
                written: Some(Written {
                    provider: "gemini".into(),
                    model: "gemini-4-neon".into(),
                    continuation_id: Some("cont_123".into()),
                    native_json: Some("[]".into()),
                }),
                started_at: Some(100),
                error: None,
                created_at: 101,
            },
            msg_ids,
        )
        .unwrap()
    }

    fn test_attachment(id: u64, filename: &str, size: u64) -> Attachment {
        Attachment {
            content_type: Some("image/png".into()),
            description: None,
            duration_secs: None,
            ephemeral: false,
            filename: filename.into(),
            flags: None,
            height: Some(100),
            id: Id::new(id),
            proxy_url: format!("https://media.discordapp.net/{filename}"),
            size,
            title: None,
            url: format!("https://cdn.discordapp.com/attachments/1/2/{filename}"),
            waveform: None,
            width: Some(100),
        }
    }

    #[test]
    fn parse_request_validates_actions_fields_and_limits() {
        assert!(parse_request(&json!({})).is_err());
        assert!(parse_request(&json!({"spoiler_attachments": false})).is_err());
        assert!(parse_request(&json!({"content": 42})).is_err());
        assert!(parse_request(&json!({"link": 123, "content": "hi"})).is_err());
        assert!(parse_request(&json!({"action": "pin"})).is_err());
        assert!(parse_request(&json!({"action": "edit", "instructions": "shorter"})).is_err());

        let too_long = "a".repeat(MAX_CONTENT_CHARS + 1);
        let err = parse_request(&json!({"content": too_long})).unwrap_err();
        assert!(err.contains("2001"), "{err}");

        let long_inst = "b".repeat(MAX_INSTRUCTIONS_CHARS + 1);
        assert!(parse_request(&json!({"action": "redo", "instructions": long_inst})).is_err());

        let exact = "a".repeat(MAX_CONTENT_CHARS);
        assert!(parse_request(&json!({"content": exact})).is_ok());

        let parsed = parse_request(&json!({
            "link": " https://discord.com/channels/1/2/3 ",
            "content": "||spoiler||",
            "spoiler_attachments": true,
            "suppress_embeds": true,
        }))
        .unwrap();
        assert_eq!(
            parsed,
            EditRequest {
                action: EditAction::Edit,
                link: Some("https://discord.com/channels/1/2/3".into()),
                content: Some("||spoiler||".into()),
                spoiler_attachments: true,
                suppress_embeds: true,
                instructions: None,
            }
        );

        let del = parse_request(&json!({"action": "delete"})).unwrap();
        assert_eq!(del.action, EditAction::Delete);

        let redo = parse_request(&json!({
            "action": "REDO",
            "instructions": " make it funnier "
        }))
        .unwrap();
        assert_eq!(redo.action, EditAction::Redo);
        assert_eq!(redo.instructions.as_deref(), Some("make it funnier"));

        assert!(parse_request(&json!({"action": "redo"})).is_ok());
        assert!(parse_request(&json!({"spoiler_attachments": true})).is_ok());
        assert!(parse_request(&json!({"suppress_embeds": true})).is_ok());
    }

    #[test]
    fn authorization_enforces_original_requester_only() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let q_alice = add_user_turn(&mut conn, None, ALICE, CH, "tell me the ending", 1001);
        let a_alice = add_bot_turn(&mut conn, Some(q_alice), CH, "He dies.", &[1002]);

        // Bob replies to Alice's answer in a multi-turn thread; Vivy answers Bob.
        let q_bob = add_user_turn(&mut conn, Some(a_alice), BOB, CH, "wait really?", 1003);
        let a_bob = add_bot_turn(&mut conn, Some(q_bob), CH, "Yes.", &[1004]);

        // Alice can edit A1, NOT A2.
        let ok_a1 = authorize_message_in_db(&conn, BOT, ALICE, CH, 1002).unwrap();
        assert_eq!(ok_a1.turn_id, a_alice);
        assert_eq!(ok_a1.question_id, q_alice);
        assert!(ok_a1.single_message());
        assert_eq!(
            authorize_message_in_db(&conn, BOT, ALICE, CH, 1004).unwrap_err(),
            NOT_OWN_REQUESTER
        );

        // Bob can edit A2, NOT A1.
        let ok_a2 = authorize_message_in_db(&conn, BOT, BOB, CH, 1004).unwrap();
        assert_eq!(ok_a2.turn_id, a_bob);
        assert_eq!(ok_a2.question_id, q_bob);
        assert_eq!(
            authorize_message_in_db(&conn, BOT, BOB, CH, 1002).unwrap_err(),
            NOT_OWN_REQUESTER
        );

        // Wrong channel in link is rejected.
        assert_eq!(
            authorize_message_in_db(&conn, BOT, ALICE, OTHER_CH, 1002).unwrap_err(),
            NOT_EDITABLE_REPLY
        );

        // User's own message or unknown message is rejected.
        assert_eq!(
            authorize_message_in_db(&conn, BOT, ALICE, CH, 1001).unwrap_err(),
            NOT_EDITABLE_REPLY
        );
        assert_eq!(
            authorize_message_in_db(&conn, BOT, ALICE, CH, 99999).unwrap_err(),
            NOT_EDITABLE_REPLY
        );

        // Chime-in (prompted by bot itself) is rejected for everyone.
        let chime_q = add_user_turn(&mut conn, None, BOT, CH, "(chime)", 2001);
        add_bot_turn(&mut conn, Some(chime_q), CH, "haha", &[2002]);
        assert_eq!(
            authorize_message_in_db(&conn, BOT, ALICE, CH, 2002).unwrap_err(),
            NOT_OWN_REQUESTER
        );
    }

    #[test]
    fn default_resolution_handles_reply_standalone_and_refuses_other_peoples_replies() {
        let mut conn = test_connection("chat", MIGRATIONS);
        // Bob had an older answer in this channel.
        let q_bob_old = add_user_turn(&mut conn, None, BOB, CH, "hi", 100);
        let a_bob_old = add_bot_turn(&mut conn, Some(q_bob_old), CH, "hello bob", &[101]);

        // Alice asked a question and got an answer.
        let q_alice = add_user_turn(&mut conn, None, ALICE, CH, "ending?", 200);
        let a_alice = add_bot_turn(&mut conn, Some(q_alice), CH, "big spoiler", &[201]);

        // Alice replies directly to A_alice -> resolves to 201.
        add_user_turn(&mut conn, Some(a_alice), ALICE, CH, "spoiler that", 202);
        let res = resolve_default_in_db(&conn, BOT, ALICE, CH, 202, false).unwrap();
        assert_eq!(
            res,
            DbResolution::Exact(AuthorizedTarget {
                channel: ChannelId::new(CH),
                message_id: MessageId::new(201),
                turn_id: a_alice,
                question_id: q_alice,
                question_messages: vec![MessageId::new(200)],
                answer_messages: vec![MessageId::new(201)],
            })
        );

        // Bob replies directly to Alice's answer -> MUST refuse for both edit and delete/redo!
        add_user_turn(&mut conn, Some(a_alice), BOB, CH, "delete that", 203);
        assert_eq!(
            resolve_default_in_db(&conn, BOT, BOB, CH, 203, false).unwrap_err(),
            NOT_OWN_REQUESTER
        );
        assert_eq!(
            resolve_default_in_db(&conn, BOT, BOB, CH, 203, true).unwrap_err(),
            NOT_OWN_REQUESTER
        );

        // Bob sends a standalone mention (no reply) -> resolves to Bob's latest answer (101).
        add_user_turn(&mut conn, None, BOB, CH, "redo your last reply", 204);
        let bob_res = resolve_default_in_db(&conn, BOT, BOB, CH, 204, true).unwrap();
        assert_eq!(
            bob_res,
            DbResolution::Exact(AuthorizedTarget {
                channel: ChannelId::new(CH),
                message_id: MessageId::new(101),
                turn_id: a_bob_old,
                question_id: q_bob_old,
                question_messages: vec![MessageId::new(100)],
                answer_messages: vec![MessageId::new(101)],
            })
        );

        // Alice replies to her own earlier question Q_alice -> resolves to A_alice (201).
        add_user_turn(&mut conn, Some(q_alice), ALICE, CH, "redo your answer", 205);
        let res_via_q = resolve_default_in_db(&conn, BOT, ALICE, CH, 205, true).unwrap();
        assert_eq!(
            res_via_q,
            DbResolution::Exact(AuthorizedTarget {
                channel: ChannelId::new(CH),
                message_id: MessageId::new(201),
                turn_id: a_alice,
                question_id: q_alice,
                question_messages: vec![MessageId::new(200)],
                answer_messages: vec![MessageId::new(201)],
            })
        );

        // Bob replies to Alice's question Q_alice -> refused.
        add_user_turn(&mut conn, Some(q_alice), BOB, CH, "delete her answer", 206);
        assert_eq!(
            resolve_default_in_db(&conn, BOT, BOB, CH, 206, true).unwrap_err(),
            NOT_OWN_REQUESTER
        );

        // After unlinking Bob's deleted message, standalone lookup no longer finds it.
        assert_eq!(store::unlink_messages(&conn, &[101]).unwrap(), 1);
        assert!(resolve_default_in_db(&conn, BOT, BOB, CH, 204, true).is_err());
    }

    #[test]
    fn multi_message_answer_resolves_whole_turn_for_delete_or_redo_and_splits_for_edit() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let q = add_user_turn(&mut conn, None, ALICE, CH, "long answer", 300);
        let a = add_bot_turn(&mut conn, Some(q), CH, "part1\npart2", &[301, 302]);

        // For edit: replying directly returns MultiReplied; standalone returns Ambiguous.
        add_user_turn(&mut conn, Some(a), ALICE, CH, "spoiler part 2", 303);
        let res = resolve_default_in_db(&conn, BOT, ALICE, CH, 303, false).unwrap();
        assert_eq!(
            res,
            DbResolution::MultiReplied {
                channel: ChannelId::new(CH),
                turn_id: a,
                question_id: q,
                question_messages: vec![MessageId::new(300)],
                answer_messages: vec![MessageId::new(301), MessageId::new(302)],
            }
        );

        add_user_turn(&mut conn, None, ALICE, CH, "spoiler part 2", 304);
        let res = resolve_default_in_db(&conn, BOT, ALICE, CH, 304, false).unwrap();
        assert_eq!(
            res,
            DbResolution::Ambiguous {
                channel: ChannelId::new(CH),
                messages: vec![MessageId::new(301), MessageId::new(302)],
            }
        );

        // For delete / redo (whole_turn = true): resolves cleanly to the whole answer!
        let whole_res = resolve_default_in_db(&conn, BOT, ALICE, CH, 304, true).unwrap();
        assert_eq!(
            whole_res,
            DbResolution::Exact(AuthorizedTarget {
                channel: ChannelId::new(CH),
                message_id: MessageId::new(301),
                turn_id: a,
                question_id: q,
                question_messages: vec![MessageId::new(300)],
                answer_messages: vec![MessageId::new(301), MessageId::new(302)],
            })
        );

        // Direct link to message 302 marks single_message = false and carries both IDs.
        let auth = authorize_message_in_db(&conn, BOT, ALICE, CH, 302).unwrap();
        assert_eq!(auth.message_id, MessageId::new(302));
        assert!(!auth.single_message());
        assert_eq!(
            auth.answer_messages,
            vec![MessageId::new(301), MessageId::new(302)]
        );
    }

    #[test]
    fn validate_live_message_guards_author_flags_attachments_and_empty_text() {
        let mut msg = test_message(json!({
            "channel_id": CH.to_string(),
            "author": {"id": ALICE.to_string(), "username": "alice", "discriminator": "0"},
            "content": "not bot",
        }));
        assert!(validate_live_message(&msg, BOT, Some("new"), false, false).is_err());

        msg.author.id = Id::new(BOT);
        msg.flags = Some(MessageFlags::IS_VOICE_MESSAGE);
        assert!(validate_live_message(&msg, BOT, Some("new"), false, false).is_err());

        msg.flags = Some(MessageFlags::IS_COMPONENTS_V2);
        assert!(validate_live_message(&msg, BOT, Some("new"), false, false).is_err());

        // Plain bot message with no attachments cannot become empty.
        msg.flags = None;
        assert!(validate_live_message(&msg, BOT, Some("   "), false, false).is_err());
        assert!(validate_live_message(&msg, BOT, None, true, false).is_err());

        // With attachments: empty text allowed, and spoiler_attachments partitions files.
        msg.attachments = vec![
            test_attachment(11, "SPOILER_already.png", 1024),
            test_attachment(22, "plot_twist.png", 2048),
        ];
        let v = validate_live_message(&msg, BOT, Some(""), true, true).unwrap();
        assert_eq!(v.keep_spoilered_ids, vec![Id::new(11)]);
        assert_eq!(v.to_spoiler_indices, vec![1]);
        assert!(v.apply_suppress_embeds);
        assert_eq!(v.note, None);

        // All already spoilered -> error if no other change, note if text also changes.
        msg.attachments = vec![test_attachment(11, "SPOILER_already.png", 1024)];
        assert!(validate_live_message(&msg, BOT, None, true, false).is_err());
        let v2 = validate_live_message(&msg, BOT, Some("||caption||"), true, false).unwrap();
        assert!(v2.to_spoiler_indices.is_empty());
        assert_eq!(
            v2.note.as_deref(),
            Some("attachments were already spoilered")
        );

        // Oversized attachment rejected before download.
        msg.attachments = vec![test_attachment(
            33,
            "huge.png",
            (MAX_SPOILER_ATTACHMENT_BYTES + 1) as u64,
        )];
        assert!(validate_live_message(&msg, BOT, None, true, false).is_err());
    }

    #[test]
    fn update_turn_text_syncs_single_and_multi_message_turns_and_clears_stale_cache() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let q = add_user_turn(&mut conn, None, ALICE, CH, "q", 400);
        let a1 = add_bot_turn(&mut conn, Some(q), CH, "old answer", &[401]);

        assert!(store::update_turn_text(&conn, a1, "old answer", "||old answer||", true).unwrap());
        let updated = store::get_turn(&conn, a1).unwrap().unwrap();
        assert_eq!(
            updated.parts,
            vec![StoredPart::Text {
                text: "||old answer||".into()
            }]
        );
        assert!(updated.continuation_id.is_none());
        assert!(updated.native_json.is_none());

        // Multi-message turn: unique chunk replaced, other chunk preserved.
        let a2 = add_bot_turn(
            &mut conn,
            Some(q),
            CH,
            "first half\n\nsecret twist",
            &[402, 403],
        );
        assert!(
            store::update_turn_text(&conn, a2, "secret twist", "||secret twist||", false).unwrap()
        );
        let updated2 = store::get_turn(&conn, a2).unwrap().unwrap();
        assert_eq!(
            updated2.parts,
            vec![StoredPart::Text {
                text: "first half\n\n||secret twist||".into()
            }]
        );
        assert!(updated2.continuation_id.is_none());
    }

    #[test]
    fn spoiler_filename_is_idempotent() {
        assert_eq!(spoiler_filename("plot.png"), "SPOILER_plot.png");
        assert_eq!(spoiler_filename("SPOILER_plot.png"), "SPOILER_plot.png");
    }
}
