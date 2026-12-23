//! Chat: "@Vivy what's in this picture?" gets an answer from the AI model, streamed into a
//! reply. Replying to an answer continues the conversation.
//!
//! - `answer.rs`: one answer: streaming, the status line, tool calls, files
//! - `apps.rs`: private helpers in the Apps menu: Explain this and Translate this
//!   Translate this
//! - `channels.rs`: names for channel mentions and links in messages, threads included
//! - `history.rs`: Discord messages to chat turns, and stored turns to model input
//! - `store.rs`: the `chat_turns` and `chat_messages` tables
//! - `tools.rs`: chat's own tools (time, channel, users, messages, pins, events)
//! - `search.rs`: the `search_messages` tool
//! - `recent.rs`: the `read_recent_messages` tool, a stretch of a channel's messages
//! - `look_back.rs`: the `look_back_at_answers` tool, her own earlier answers step by step
//! - `chime.rs`: reading along now and then without being mentioned, and maybe reacting
//! - `emoji.rs`: the server's custom emoji, described once from their pictures
//! - `poll.rs`: the `create_poll` tool, a Discord poll when someone asks for one
//! - `react.rs`: the `react_to_message` tool, her own reactions while she answers
//! - `edit.rs`: the `edit_message` tool, editing her own replies when the requester asks
//! - `prompt.md`: the system prompt
//!
//! Reactions on an answer, from the person who asked: ❌ stops it while it's being written
//! and deletes it once it's done, 🔁 writes it again.

mod answer;
pub mod apps;
mod avatar;
mod blocklist;
mod channels;
pub(super) mod chime;
mod edit;
mod emoji;
pub mod history;
mod look_back;
mod open_files;
mod poll;
mod react;
mod recent;
mod search;
mod store;
mod tools;

use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use twilight_model::channel::message::{EmojiReactionType, MessageFlags};

use crate::util::discord::{
    ChannelId, Draft, GatewayReaction, GuildId, Message, MessageId, UserId, error_code,
    error_status, get_message, ping_replied, remove_reaction,
};
use crate::util::text::break_boundary_tags;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use self::answer::{End, Job};
use self::store::{NewTurn, StoredPart};
use crate::ai::{ChatProvider, Input, Part, Role, ToolConcurrency, ToolDef, ToolReply};
use crate::core::feature::EventInterests;
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, Feature, Mention, Result, Stat, user_error,
};
use crate::util::media;
use crate::util::reply::LiveReply;
use crate::util::shorten;

const STOP: &str = "❌";
const REGENERATE: &str = "🔁";
const RETRYING_STATUS: &str = "-# 🔁 Retrying…";

#[derive(Default)]
pub struct Chat {
    /// Answers being written right now, so ❌ can stop them.
    running: Mutex<Vec<Running>>,
    chime: chime::Chime,
}

struct Running {
    requester: UserId,
    /// The question being answered, once known. Keeps concurrent 🔁 runs from overlapping
    /// even when a voice-only answer has no text messages left to reuse.
    question_id: Option<i64>,
    cancel: CancellationToken,
    /// The answer's Discord messages, filled in as they're sent.
    message_ids: Arc<Mutex<Vec<MessageId>>>,
}

#[async_trait]
impl Feature for Chat {
    fn name(&self) -> &'static str {
        "chat"
    }

    fn interests(&self) -> EventInterests {
        EventInterests::MESSAGES | EventInterests::REACTIONS
    }

    fn commands(&self) -> Vec<Command> {
        vec![apps::explain_this(), apps::translate_this()]
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    /// The empty prefix: every mention no other feature claimed.
    fn mention_prefixes(&self) -> &'static [&'static str] {
        &[""]
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let answers = ctx.db.read(|conn| Ok(store::answers(conn)?)).await?;
        Ok(vec![Stat::new("Answers", answers)])
    }

    fn tools(&self) -> Vec<ToolDef> {
        let mut defs = tools::defs();
        defs.push(avatar::def());
        defs.push(emoji::def());
        defs.push(emoji::describe_def());
        defs.push(look_back::def());
        defs.push(react::def());
        defs.push(edit::def());
        defs.push(poll::def());
        defs.push(blocklist::def());
        defs
    }

    fn tools_for_provider(&self, opens_files: bool) -> Vec<ToolDef> {
        let mut defs = self.tools();
        answer::apply_provider_tool_overrides(&mut defs, opens_files);
        defs
    }

    fn tool_status(&self, tool: &str, _args: &Value) -> Option<&'static str> {
        Some(match tool {
            "get_current_time" => "🕒 Checking the time…",
            "get_channel_info" | "list_channels" => "🧭 Looking around the server…",
            "get_user_info" => "👤 Checking user info…",
            avatar::TOOL => "🖼️ Looking at a profile picture…",
            "read_recent_messages" => "📜 Reading the chat…",
            "get_message" => "🔗 Opening a message…",
            "search_messages" => "🔍 Searching messages…",
            "get_pinned_messages" => "📌 Reading the pins…",
            "list_server_events" => "📅 Checking the events…",
            "list_server_emoji" => "😀 Looking at the emoji…",
            emoji::DESCRIBE_TOOL => "😀 Checking an emoji…",
            look_back::TOOL => "🪞 Looking back at what I did…",
            react::TOOL => "✨ Reacting…",
            edit::TOOL => "✏️ Editing my message…",
            poll::TOOL => "📊 Making a poll…",
            blocklist::TOOL => "🚫 Checking my blocklist…",
            _ => return None,
        })
    }

    fn dynamic_tool_status(&self, tool: &str, args: &Value) -> Option<String> {
        match tool {
            "search_messages" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                Some(match query {
                    Some(q) => format!("🔍 Searching messages for “{}”…", shorten(q, 50)),
                    None => "🔍 Searching messages…".to_string(),
                })
            }
            "get_message" => {
                let open_files = args
                    .get("open_files")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let link_count = args
                    .get("links")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if open_files {
                    Some("📎 Opening message files…".to_string())
                } else if link_count > 1 {
                    Some(format!("🔗 Opening {link_count} messages…"))
                } else {
                    Some("🔗 Opening a message…".to_string())
                }
            }
            "read_recent_messages" => {
                let count = args.get("count").and_then(Value::as_u64);
                Some(match count {
                    Some(n) if n > 0 => format!("📜 Reading {n} recent messages…"),
                    _ => "📜 Reading the chat…".to_string(),
                })
            }
            "get_user_info" => {
                let users: Vec<&str> = args
                    .get("users")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .filter(|v: &Vec<&str>| !v.is_empty())
                    .or_else(|| {
                        args.get("user")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| vec![s])
                    })
                    .unwrap_or_default();
                let label = match users.as_slice() {
                    [] => "👤 Checking user info…".to_string(),
                    [one] => {
                        if one.starts_with("<@") || one.chars().all(|c| c.is_ascii_digit()) {
                            "👤 Checking user info…".to_string()
                        } else {
                            format!("👤 Looking up {}…", shorten(one, 40))
                        }
                    }
                    many => format!("👤 Looking up {} users…", many.len()),
                };
                Some(label)
            }
            react::TOOL => {
                if args.get("remove").and_then(Value::as_bool).unwrap_or(false) {
                    Some("✨ Removing reaction…".to_string())
                } else {
                    Some("✨ Reacting…".to_string())
                }
            }
            edit::TOOL => match args.get("action").and_then(Value::as_str) {
                Some("delete") => Some("🗑️ Deleting my message…".to_string()),
                Some("redo") => Some("🔄 Redoing my message…".to_string()),
                _ if args
                    .get("spoiler_attachments")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    && args.get("content").is_none() =>
                {
                    Some("🫣 Spoilering attachment…".to_string())
                }
                _ => Some("✏️ Editing my message…".to_string()),
            },
            blocklist::TOOL => Some(match args.get("action").and_then(Value::as_str) {
                Some("add") => "🚫 Adding to my blocklist…".to_string(),
                Some("remove") => "🚫 Removing from my blocklist…".to_string(),
                Some("list") => "🚫 Checking my blocklist…".to_string(),
                _ => "🚫 Updating my blocklist…".to_string(),
            }),
            _ => self.tool_status(tool, args).map(str::to_string),
        }
    }

    fn tool_concurrency(&self, tool: &str, args: &Value) -> ToolConcurrency {
        match tool {
            "get_current_time"
            | "get_channel_info"
            | "list_channels"
            | "get_user_info"
            | "get_pinned_messages"
            | "list_server_events"
            | "get_message"
            | "list_server_emoji"
            | avatar::TOOL
            | look_back::TOOL
            | "search_messages"
            | "read_recent_messages" => ToolConcurrency::ReadOnly,
            blocklist::TOOL if args.get("action").and_then(Value::as_str) == Some("list") => {
                ToolConcurrency::ReadOnly
            }
            _ => ToolConcurrency::Mutating,
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<String> {
        match name {
            "list_server_emoji" => emoji::list(ctx, asker).await,
            emoji::DESCRIBE_TOOL => emoji::describe_one(ctx, asker, args).await,
            look_back::TOOL => look_back::run(ctx, asker, args).await,
            react::TOOL => react::run(ctx, asker, args).await,
            edit::TOOL => edit::run(self, ctx, asker, args).await,
            poll::TOOL => poll::run(ctx, asker, args).await,
            blocklist::TOOL => blocklist::run(ctx, asker, args).await,
            _ => tools::run(ctx, asker, name, args).await,
        }
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        match name {
            avatar::TOOL => avatar::run(ctx, asker, args).await,
            "get_message" => tools::message_with_pictures(ctx, asker, args).await,
            _ => Ok(self.run_tool(ctx, asker, name, args).await?.into()),
        }
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        // Read the chime-in settings now, so typos in them are warned about at startup.
        self.chime.settings(ctx);
        emoji::spawn(ctx);
        Ok(())
    }

    async fn on_mention(&self, ctx: &BotCtx, msg: &Message, rest: &str) -> Result<Mention> {
        // People who lost chat on her blocklist get a curt answer from the cheap model.
        if blocklist::blocks(ctx, msg.author.id, "chat").await {
            blocklist::answer_curtly(ctx, msg).await?;
            return Ok(Mention::Handled);
        }
        let provider = provider(ctx)?;
        // The reply starts now, as "💭 Thinking…", before the slow part: waiting for link
        // previews, downloading pictures, reading video frames. Otherwise a question with a
        // few phone photos shows nothing for many seconds.
        let mut reply = LiveReply::new(msg.channel_id, Some(msg.id));
        let placeholder = answer::placeholder();
        let (show_result, msg) = tokio::join!(
            reply.show(&ctx.http, &placeholder),
            media::with_previews(&ctx.http, msg)
        );
        if let Err(err) = show_result {
            warn!("couldn't start the reply: {err:#}");
        }
        // Register right away so ❌ on "💭 Thinking…" cancels before answering starts.
        let Some(registered) = self.try_register(msg.author.id, None, reply.message_ids()) else {
            return Ok(Mention::Handled);
        };

        let setup = async {
            if registered.cancel.is_cancelled() {
                return Ok(None);
            }
            let asker = Asker {
                user: msg.author.id,
                guild: msg.guild_id,
                channel: msg.channel_id,
                message: msg.id,
                posted: Default::default(),
            };
            let owner = history::is_owner_command(ctx, &msg);
            let parent_fut = async {
                match &msg.referenced_message {
                    Some(referenced) => {
                        Some(history::turn_for_reference(ctx, referenced, msg.guild_id).await)
                            .transpose()
                    }
                    None => Ok(None),
                }
            };
            let (parent_res, mut parts, linked) = tokio::join!(
                parent_fut,
                history::read_message(ctx, &msg, rest, false, owner),
                history::linked_messages(ctx, &asker, rest)
            );
            let parent_id = parent_res?;
            // Messages the question links to come with it, so she reads them without asking.
            parts.extend(linked);
            if registered.cancel.is_cancelled() {
                return Ok(None);
            }
            let question = NewTurn {
                parent_id,
                role: Role::User,
                author_id: msg.author.id.get(),
                channel_id: msg.channel_id.get(),
                parts,
                written: None,
                started_at: None,
                error: None,
                created_at: Utc::now().timestamp(),
            };
            let message_id = msg.id.get();
            let question_id = ctx
                .db
                .call(move |conn| store::add_turn(conn, &question, &[message_id]))
                .await
                .context("saving the question")?;
            Ok::<_, anyhow::Error>(Some((asker, question_id)))
        }
        .await;

        let (asker, question_id) = match setup {
            Ok(Some(ready)) => ready,
            Ok(None) => {
                cleanup_reply(ctx, msg.channel_id, &reply.message_ids()).await;
                info!("answer stopped with ❌");
                return Ok(Mention::Handled);
            }
            Err(err) => {
                cleanup_reply(ctx, msg.channel_id, &reply.message_ids()).await;
                return Err(err);
            }
        };
        registered.set_question_id(question_id);

        self.answer(
            ctx,
            provider.as_ref(),
            asker,
            question_id,
            reply,
            registered,
            true,
            None,
        )
        .await?;
        Ok(Mention::Handled)
    }

    /// Every message might make her chime in.
    async fn on_message(&self, ctx: &BotCtx, msg: &Message) -> Result<()> {
        self.chime.on_message(ctx, msg).await
    }

    async fn on_reaction_add(&self, ctx: &BotCtx, reaction: &GatewayReaction) -> Result<()> {
        let EmojiReactionType::Unicode { name: emoji } = &reaction.emoji else {
            return Ok(());
        };
        let user = reaction.user_id;
        // Discord says whose message it is; skip the lookups for everyone else's.
        if reaction
            .message_author_id
            .is_some_and(|author| author != ctx.bot_id)
        {
            return Ok(());
        }
        match emoji.as_str() {
            STOP => {
                if self.is_running(reaction.message_id) {
                    if self.stop(reaction.message_id, user) {
                        // Taken away again, like 🔁: the status says a second ❌ deletes
                        // the answer, and that one should be a fresh press.
                        let _ = remove_reaction(&ctx.http, reaction).await;
                    }
                    Ok(())
                } else {
                    self.delete(ctx, reaction, user).await
                }
            }
            REGENERATE => self.regenerate(ctx, reaction, user).await,
            _ => Ok(()),
        }
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        apps::on_component(ctx, interaction, action).await
    }
}

fn provider(ctx: &BotCtx) -> Result<Arc<dyn ChatProvider>> {
    ctx.ai
        .chat()
        .ok_or_else(|| user_error("Chat is turned off: the bot has no AI key."))
}

impl Chat {
    /// Registers an in-flight answer in `self.running` if no overlapping answer is already
    /// running for the same question or any of `initial_ids`.
    fn try_register(
        &self,
        requester: UserId,
        question_id: Option<i64>,
        initial_ids: Vec<MessageId>,
    ) -> Option<Registered<'_>> {
        let cancel = CancellationToken::new();
        let message_ids = Arc::new(Mutex::new(initial_ids.clone()));
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let busy = running.iter().any(|r| {
            let same_question = question_id.is_some() && r.question_id == question_id;
            let ids = r.message_ids.lock().unwrap_or_else(|e| e.into_inner());
            same_question || initial_ids.iter().any(|id| ids.contains(id))
        });
        if busy {
            return None;
        }
        running.push(Running {
            requester,
            question_id,
            cancel: cancel.clone(),
            message_ids: message_ids.clone(),
        });
        Some(Registered {
            running: &self.running,
            cancel,
            message_ids,
        })
    }

    /// Answers the question turn `question_id` into `reply`, and saves the answer.
    /// Returns the final answer outcome (`End` status and posted/edited message IDs).
    #[allow(clippy::too_many_arguments)]
    async fn answer(
        &self,
        ctx: &BotCtx,
        provider: &dyn ChatProvider,
        asker: Asker,
        question_id: i64,
        reply: LiveReply,
        registered: Registered<'_>,
        cleanup_placeholder_on_error: bool,
        redo_guidance: Option<String>,
    ) -> Result<(End, Vec<MessageId>)> {
        let cancel = registered.cancel.clone();
        let message_ids = registered.message_ids.clone();
        let _registered = registered;

        let prepare = async {
            let turns = chime::settings(ctx).history_turns.max(1);
            let mut chain = ctx
                .db
                .read(move |conn| store::chain(conn, question_id, turns))
                .await?;
            let voice_available = answer::has_voice_tool(ctx, &asker);
            // The features' context is saved with the question the first time it's answered,
            // so a later request (🔁, or the rest of the conversation) sends the question
            // exactly as before.
            let has_context = chain.last().is_some_and(|question| {
                question
                    .parts
                    .iter()
                    .any(|p| matches!(p, StoredPart::Context { .. }))
            });
            let fresh = needs_self_context(&chain);
            let (mut input, maybe_texts) = tokio::join!(
                history::build_input(ctx, provider, &chain, voice_available),
                async {
                    if has_context {
                        None
                    } else {
                        Some(answer::context_for(ctx, &asker, fresh).await)
                    }
                }
            );
            if let Some(raw_texts) = maybe_texts {
                let texts = if fresh {
                    raw_texts
                } else {
                    let prior = prior_context_tags(&chain);
                    diff_follow_up_context(raw_texts, &prior)
                };
                if !texts.is_empty() {
                    let parts: Vec<StoredPart> = texts
                        .iter()
                        .map(|text| StoredPart::Context { text: text.clone() })
                        .collect();
                    let parts_for_chain = parts.clone();
                    ctx.db
                        .call(move |conn| store::add_parts(conn, question_id, &parts))
                        .await
                        .context("saving the question's context")?;
                    if let Some(last) = chain.last_mut() {
                        last.parts.extend(parts_for_chain);
                    }
                    add_context(&mut input, &texts);
                }
            }
            // Transient redo instructions (never persisted onto the original question turn in DB).
            if let Some(note) = redo_guidance
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let block = format_redo_guidance(note);
                append_system_part(&mut input, block.clone());
                if let Some(last) = chain.last_mut() {
                    last.parts.push(StoredPart::Context { text: block });
                }
            }
            Ok::<_, anyhow::Error>((input, chain, voice_available))
        }
        .await;

        let (input, chain, voice_available) = match prepare {
            Ok(ready) => ready,
            Err(err) => {
                if cleanup_placeholder_on_error {
                    cleanup_reply(ctx, asker.channel, &reply.message_ids()).await;
                }
                return Err(err);
            }
        };

        let started_at = Utc::now().timestamp();
        let job = Job {
            asker: asker.clone(),
            reply,
            input,
            cancel,
            message_ids: message_ids.clone(),
            full_history: Some((chain, voice_available)),
        };
        let outcome = answer::run(ctx, provider, job).await;

        match &outcome.end {
            End::Finished => info!("answered"),
            End::Stopped => info!("answer stopped with ❌"),
            // The error is already shown in the reply's status line, so only log it.
            End::Failed(err) => error!("answering failed: {err:#}"),
        }
        if outcome.message_ids.is_empty() {
            return Ok((outcome.end, outcome.message_ids));
        }
        // Kept so she can look back at what went wrong (`look_back_at_answers`).
        let error = match &outcome.end {
            End::Finished => None,
            End::Stopped => Some("stopped with ❌".to_string()),
            End::Failed(err) => Some(format!("{err:#}")),
        };
        let answer_turn = NewTurn {
            parent_id: Some(question_id),
            role: Role::Assistant,
            author_id: ctx.bot_id.get(),
            channel_id: asker.channel.get(),
            parts: vec![StoredPart::Text { text: outcome.text }],
            written: outcome.written,
            started_at: Some(started_at),
            error,
            created_at: Utc::now().timestamp(),
        };
        let ids: Vec<u64> = outcome.message_ids.iter().map(|id| id.get()).collect();
        ctx.db
            .call(move |conn| store::add_turn(conn, &answer_turn, &ids))
            .await
            .context("saving the answer")?;
        Ok((outcome.end, outcome.message_ids))
    }

    /// ❌: stops the answer that `message` belongs to, if `user` asked for it. Returns
    /// whether there was one to stop.
    fn stop(&self, message: MessageId, user: UserId) -> bool {
        let mut stopped = false;
        for running in self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if running.requester == user
                && running
                    .message_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&message)
            {
                running.cancel.cancel();
                stopped = true;
            }
        }
        stopped
    }

    fn is_running(&self, message: MessageId) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| {
                r.message_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&message)
            })
    }

    /// 🔁: writes the answer again, in the same messages, if `user` asked the question.
    async fn regenerate(
        &self,
        ctx: &BotCtx,
        reaction: &GatewayReaction,
        user: UserId,
    ) -> Result<()> {
        if self.is_running(reaction.message_id) {
            return Ok(());
        }
        if blocklist::blocks(ctx, user, "chat").await {
            let _ = remove_reaction(&ctx.http, reaction).await;
            return Ok(());
        }
        let Some(found) = find_answer(ctx, reaction.message_id, user).await? else {
            return Ok(());
        };
        let provider = provider(ctx)?;
        // Register before removing reactions or inspecting/deleting voice messages, so a
        // second 🔁 or an ❌ in the meantime sees this regeneration as running.
        let Some(registered) =
            self.try_register(user, Some(found.question_id), found.answer_messages.clone())
        else {
            return Ok(());
        };
        // Take the reaction away again, so it can be used for the next try.
        let _ = remove_reaction(&ctx.http, reaction).await;
        info!("writing an answer again for 🔁");
        let _ = self
            .run_regenerate(
                ctx,
                provider.as_ref(),
                reaction.guild_id,
                reaction.channel_id,
                user,
                found,
                registered,
                None,
            )
            .await?;
        Ok(())
    }

    /// Rewrites an earlier answer in place for `edit_message(action="redo")`, returning the
    /// resulting message IDs or a user-facing error if busy, cancelled, or failed.
    pub(super) async fn redo_answer(
        &self,
        ctx: &BotCtx,
        guild: Option<GuildId>,
        channel: ChannelId,
        user: UserId,
        found: FoundAnswer,
        guidance: Option<String>,
    ) -> Result<Vec<MessageId>> {
        let provider = provider(ctx)?;
        let Some(registered) =
            self.try_register(user, Some(found.question_id), found.answer_messages.clone())
        else {
            return Err(user_error(
                "That message is currently being updated or deleted — wait a moment and try again.",
            ));
        };
        let (end, ids) = self
            .run_regenerate(
                ctx,
                provider.as_ref(),
                guild,
                channel,
                user,
                found,
                registered,
                guidance,
            )
            .await?;
        match end {
            End::Finished => Ok(ids),
            End::Stopped => Err(user_error("Redoing that reply was stopped with ❌.")),
            End::Failed(err) => Err(user_error(format!("Couldn't redo that reply: {err:#}"))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_regenerate(
        &self,
        ctx: &BotCtx,
        provider: &dyn ChatProvider,
        guild: Option<GuildId>,
        channel: ChannelId,
        user: UserId,
        found: FoundAnswer,
        registered: Registered<'_>,
        guidance: Option<String>,
    ) -> Result<(End, Vec<MessageId>)> {
        let question_message = found.question_messages.first().copied();
        let fallback_msg = found
            .answer_messages
            .first()
            .copied()
            .unwrap_or(MessageId::new(1));
        let asker = Asker {
            user,
            guild,
            channel,
            message: question_message.unwrap_or(fallback_msg),
            posted: Default::default(),
        };
        // Voice messages can't be edited into text: they go, and the new answer may send
        // new ones.
        let mut text_messages = Vec::new();
        for id in found.answer_messages {
            let voice = match get_message(&ctx.http, channel, id).await {
                Ok(message) => message
                    .flags
                    .is_some_and(|flags| flags.contains(MessageFlags::IS_VOICE_MESSAGE)),
                // Already deleted: nothing to reuse.
                Err(_) => continue,
            };
            if voice {
                let _ = ctx.http.delete_message(channel, id).await;
            } else {
                text_messages.push(id);
            }
        }
        *registered
            .message_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = text_messages.clone();
        if registered.cancel.is_cancelled() {
            info!("answer stopped with ❌");
            return Ok((End::Stopped, Vec::new()));
        }
        // Show immediate retry feedback on the first message before `prepare` reloads history.
        // If the previous answer was voice-only (so `text_messages` is empty), post a fresh
        // status placeholder right away so there isn't a silent gap while regenerating.
        let (reply, cleanup_placeholder) = if let Some(&first_id) = text_messages.first() {
            let _ = Draft::new()
                .content(RETRYING_STATUS)
                .allowed_mentions(ping_replied())
                .remove_all_files()
                .components(Vec::new())
                .edit(&ctx.http, channel, first_id)
                .await;
            (
                LiveReply::resume(channel, question_message, &text_messages),
                false,
            )
        } else {
            let mut fresh = LiveReply::new(channel, question_message);
            if let Err(err) = fresh.show(&ctx.http, &[RETRYING_STATUS.to_string()]).await {
                warn!("couldn't start retry placeholder for voice reply: {err:#}");
            }
            *registered
                .message_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = fresh.message_ids();
            (fresh, true)
        };
        self.answer(
            ctx,
            provider,
            asker,
            found.question_id,
            reply,
            registered,
            cleanup_placeholder,
            guidance,
        )
        .await
    }

    /// ❌ on a finished answer: deletes its messages, if `user` asked the question.
    async fn delete(&self, ctx: &BotCtx, reaction: &GatewayReaction, user: UserId) -> Result<()> {
        let Some(found) = find_answer(ctx, reaction.message_id, user).await? else {
            return Ok(());
        };
        // Claim the question and its messages in `self.running` before deleting so a
        // concurrent 🔁 cannot start regenerating into messages being deleted. If 🔁 already
        // registered while `find_answer` was running, stop that regeneration instead.
        let Some(_registered) =
            self.try_register(user, Some(found.question_id), found.answer_messages.clone())
        else {
            if self.stop(reaction.message_id, user) {
                let _ = remove_reaction(&ctx.http, reaction).await;
            }
            return Ok(());
        };
        let mut unlinked = Vec::new();
        for message in found.answer_messages {
            // A part someone already deleted is fine.
            match ctx
                .http
                .delete_message(reaction.channel_id, message)
                .await
                .map_err(anyhow::Error::from)
            {
                Ok(_) => unlinked.push(message.get()),
                Err(err) if error_status(&err) == Some(404) || error_code(&err) == Some(10008) => {
                    unlinked.push(message.get());
                }
                Err(err) => warn!("couldn't delete an answer message: {err}"),
            }
        }
        if !unlinked.is_empty() {
            let _ = ctx
                .db
                .call(move |conn| {
                    store::unlink_messages(conn, &unlinked)?;
                    Ok(())
                })
                .await;
        }
        info!("answer deleted with ❌");
        Ok(())
    }

    /// Deletes all messages of a finished answer for `edit_message(action="delete")`,
    /// returning how many messages were deleted (or already absent).
    pub(super) async fn delete_answer(
        &self,
        ctx: &BotCtx,
        channel: ChannelId,
        user: UserId,
        found: FoundAnswer,
    ) -> Result<usize> {
        let Some(_registered) =
            self.try_register(user, Some(found.question_id), found.answer_messages.clone())
        else {
            return Err(user_error(
                "That message is currently being updated or deleted — wait a moment and try again.",
            ));
        };
        let mut unlinked = Vec::new();
        let mut last_err = None;
        for message in found.answer_messages {
            match ctx
                .http
                .delete_message(channel, message)
                .await
                .map_err(anyhow::Error::from)
            {
                Ok(_) => unlinked.push(message.get()),
                Err(err) if error_status(&err) == Some(404) || error_code(&err) == Some(10008) => {
                    unlinked.push(message.get());
                }
                Err(err) => {
                    warn!(%channel, %message, "couldn't delete own chat message: {err}");
                    last_err = Some(err);
                }
            }
        }
        let deleted = unlinked.len();
        if !unlinked.is_empty()
            && let Err(err) = ctx
                .db
                .call(move |conn| {
                    store::unlink_messages(conn, &unlinked)?;
                    Ok(())
                })
                .await
        {
            warn!("deleted Discord messages but couldn't unlink chat_messages: {err:#}");
        }
        if deleted == 0
            && let Some(err) = last_err
        {
            return Err(user_error(format!(
                "Discord didn't let me delete that message: {err:#}"
            )));
        }
        Ok(deleted)
    }
}

/// Removes a running answer from the list when dropped.
struct Registered<'a> {
    running: &'a Mutex<Vec<Running>>,
    cancel: CancellationToken,
    message_ids: Arc<Mutex<Vec<MessageId>>>,
}

impl Registered<'_> {
    fn set_question_id(&self, question_id: i64) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = running
            .iter_mut()
            .find(|r| Arc::ptr_eq(&r.message_ids, &self.message_ids))
        {
            entry.question_id = Some(question_id);
        }
    }
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        // A poisoned lock only means another task panicked; the list is still usable.
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        running.retain(|r| !Arc::ptr_eq(&r.message_ids, &self.message_ids));
    }
}

/// Deletes the "💭 Thinking…" placeholder when pre-answer setup fails or is cancelled.
async fn cleanup_reply(ctx: &BotCtx, channel: ChannelId, ids: &[MessageId]) {
    for &id in ids {
        if let Err(err) = ctx.http.delete_message(channel, id).await {
            warn!("couldn't delete placeholder reply: {err}");
        }
    }
}

/// Whether `<vivy_self>` needs to be injected for this answer: true when no turn in `chain`
/// already carries `<vivy_self>` (for example, replies to non-chat bot cards/routines or long
/// threads whose first turn aged past `history_turns`).
fn needs_self_context(chain: &[store::Turn]) -> bool {
    !chain.iter().any(|turn| {
        turn.parts.iter().any(|p| match p {
            StoredPart::Context { text } | StoredPart::Text { text } => {
                text.contains("<vivy_self>")
            }
            _ => false,
        })
    })
}

/// Puts the features' context in front of the question, the last turn of the input, the
/// same way [`history`] sends it again later.
fn add_context(input: &mut Input, texts: &[String]) {
    let turns = match input {
        Input::Full(turns) => turns,
        Input::After { new, .. } => new,
    };
    if let (Some(question), Some(block)) = (turns.last_mut(), history::context_block(texts)) {
        question.parts.insert(0, Part::System(block));
    }
}

/// Appends a transient system instruction to the latest turn of `input`.
fn append_system_part(input: &mut Input, text: String) {
    let turns = match input {
        Input::Full(turns) => turns,
        Input::After { new, .. } => new,
    };
    if let Some(question) = turns.last_mut() {
        question.parts.push(Part::System(text));
    }
}

/// Wraps optional redo guidance from the requester in a boundary-safe `<redo_guidance>` tag.
fn format_redo_guidance(note: &str) -> String {
    format!(
        "<redo_guidance>\nThe requester asked you to redo your answer to this message with the following guidance:\n{}\nWrite the replacement answer directly without acknowledging the redo request itself.\n</redo_guidance>",
        break_boundary_tags(note)
    )
}

const DIFFED_CONTEXT_TAGS: [&str; 3] = ["vivy_mood", "memory_files", "asker_about"];

/// Extracts the full `<tag ...>...</tag>` substring from `text` if present.
fn extract_tag_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open_plain = format!("<{tag}>");
    let open_attr = format!("<{tag} ");
    let start = match (text.find(&open_plain), text.find(&open_attr)) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let open_end = start + text[start..].find('>')? + 1;
    let close_tag = format!("</{tag}>");
    let close_rel = text[open_end..].find(&close_tag)?;
    Some(&text[start..open_end + close_rel + close_tag.len()])
}

/// Collects the latest prior `<vivy_mood>`, `<memory_files>`, and `<asker_about>` block
/// seen anywhere in `chain`'s `StoredPart::Context` parts.
fn prior_context_tags(chain: &[store::Turn]) -> std::collections::HashMap<&'static str, String> {
    let mut prior = std::collections::HashMap::new();
    for turn in chain {
        for part in &turn.parts {
            if let StoredPart::Context { text } = part {
                for tag in DIFFED_CONTEXT_TAGS {
                    if let Some(block) = extract_tag_block(text, tag) {
                        prior.insert(tag, block.to_string());
                    }
                }
            }
        }
    }
    prior
}

/// Omits any `<vivy_mood>`, `<memory_files>`, or `<asker_about>` block from `texts` that is
/// byte-identical to the latest prior occurrence in `prior`, dropping entries that become
/// empty so follow-up turns omit redundant context.
fn diff_follow_up_context(
    texts: Vec<String>,
    prior: &std::collections::HashMap<&'static str, String>,
) -> Vec<String> {
    if prior.is_empty() {
        return texts;
    }
    let mut out = Vec::with_capacity(texts.len());
    for mut entry in texts {
        for tag in DIFFED_CONTEXT_TAGS {
            if let Some(prev) = prior.get(tag)
                && let Some(cur) = extract_tag_block(&entry, tag)
                && cur == prev.as_str()
            {
                let cur_owned = cur.to_string();
                entry = entry.replacen(&cur_owned, "", 1);
            }
        }
        let cleaned: Vec<&str> = entry
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
            .collect();
        if !cleaned.is_empty() {
            out.push(cleaned.join("\n"));
        }
    }
    out
}

/// An answer and the question it answers, found from one of the answer's messages.
pub(super) struct FoundAnswer {
    pub(super) question_id: i64,
    pub(super) question_messages: Vec<MessageId>,
    pub(super) answer_messages: Vec<MessageId>,
}

/// The answer that `message` is part of, if it is an answer and `user` asked the question.
async fn find_answer(
    ctx: &BotCtx,
    message: MessageId,
    user: UserId,
) -> Result<Option<FoundAnswer>> {
    let message = message.get();
    let found = ctx
        .db
        .read(move |conn| {
            let Some(answer) = store::turn_for_message(conn, message)? else {
                return Ok(None);
            };
            let Some(question_id) = answer.parent_id.filter(|_| answer.role == Role::Assistant)
            else {
                return Ok(None);
            };
            let Some(question) = store::get_turn(conn, question_id)? else {
                return Ok(None);
            };
            if question.author_id != user.get() {
                return Ok(None);
            }
            let ids = |turn| -> anyhow::Result<Vec<MessageId>> {
                Ok(store::messages_of(conn, turn)?
                    .into_iter()
                    .map(MessageId::new)
                    .collect())
            };
            Ok(Some(FoundAnswer {
                question_id,
                question_messages: ids(question_id)?,
                answer_messages: ids(answer.id)?,
            }))
        })
        .await?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_register_blocks_overlapping_messages_and_voice_only_same_question() {
        let chat = Chat::default();
        let alice = UserId::new(1);
        let bob = UserId::new(2);
        let m1 = MessageId::new(100);
        let m2 = MessageId::new(101);

        // Voice-only regeneration: empty message list, keyed by question_id.
        let voice_reg = chat.try_register(alice, Some(42), vec![]).unwrap();
        assert!(chat.try_register(alice, Some(42), vec![]).is_none());
        // A different question with empty message_ids is not blocked.
        let other_reg = chat.try_register(alice, Some(43), vec![]).unwrap();
        drop(other_reg);
        drop(voice_reg);
        // Once dropped, the same question can register again.
        assert!(chat.try_register(alice, Some(42), vec![]).is_some());

        // Overlapping message IDs are blocked and ❌ cancels only for the requester.
        let reg = chat.try_register(alice, None, vec![m1]).unwrap();
        assert!(chat.is_running(m1));
        assert!(chat.try_register(alice, None, vec![m1, m2]).is_none());
        assert!(!chat.stop(m1, bob));
        assert!(!reg.cancel.is_cancelled());
        assert!(chat.stop(m1, alice));
        assert!(reg.cancel.is_cancelled());
        drop(reg);
        assert!(!chat.is_running(m1));
    }

    #[test]
    fn delete_and_regenerate_registration_are_mutually_exclusive() {
        let chat = Chat::default();
        let alice = UserId::new(1);
        let m1 = MessageId::new(200);
        let m2 = MessageId::new(201);

        // When regenerate claims the answer first, a racing delete's try_register fails and
        // falls back to stopping the in-flight regeneration.
        let regen = chat.try_register(alice, Some(77), vec![m1, m2]).unwrap();
        assert!(chat.try_register(alice, Some(77), vec![m1, m2]).is_none());
        assert!(chat.stop(m2, alice));
        assert!(regen.cancel.is_cancelled());
        drop(regen);

        // When delete claims the answer first, a racing regenerate is blocked until delete drops.
        let deleting = chat.try_register(alice, Some(77), vec![m1, m2]).unwrap();
        assert!(chat.is_running(m1));
        assert!(chat.try_register(alice, Some(77), vec![m1, m2]).is_none());
        drop(deleting);
        assert!(!chat.is_running(m1));
    }

    #[test]
    fn dynamic_tool_status_formats_search_and_blocklist_actions() {
        let chat = Chat::default();
        assert_eq!(
            chat.dynamic_tool_status("search_messages", &serde_json::json!({"query": "pizza"})),
            Some("🔍 Searching messages for “pizza”…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status("search_messages", &serde_json::json!({})),
            Some("🔍 Searching messages…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(blocklist::TOOL, &serde_json::json!({"action": "add"})),
            Some("🚫 Adding to my blocklist…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(blocklist::TOOL, &serde_json::json!({"action": "remove"})),
            Some("🚫 Removing from my blocklist…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(blocklist::TOOL, &serde_json::json!({"action": "list"})),
            Some("🚫 Checking my blocklist…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status("get_current_time", &serde_json::json!({})),
            Some("🕒 Checking the time…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status("get_user_info", &serde_json::json!({"users": ["Cherry"]})),
            Some("👤 Looking up Cherry…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(
                "get_user_info",
                &serde_json::json!({"users": ["Cherry", "Bob"]})
            ),
            Some("👤 Looking up 2 users…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status("get_user_info", &serde_json::json!({})),
            Some("👤 Checking user info…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status("get_user_info", &serde_json::json!({"user": "Cherry"})),
            Some("👤 Looking up Cherry…".to_string())
        );
        assert_eq!(
            chat.interests(),
            EventInterests::MESSAGES | EventInterests::REACTIONS
        );
    }

    #[test]
    fn needs_self_context_detects_missing_vivy_self_even_with_assistant_turns() {
        let make_turn = |role: Role, parts: Vec<StoredPart>| store::Turn {
            id: 1,
            parent_id: None,
            role,
            author_id: 1,
            parts,
            provider: None,
            model: None,
            continuation_id: None,
            native_json: None,
            channel_id: 1,
            started_at: None,
            error: None,
            created_at: 0,
        };
        // Non-chat bot card turn followed by a user reply: assistant turn has no <vivy_self>.
        let non_chat_reply = vec![
            make_turn(
                Role::Assistant,
                vec![StoredPart::Text {
                    text: "Routine output".into(),
                }],
            ),
            make_turn(
                Role::User,
                vec![StoredPart::Text {
                    text: "<user name=\"Cherry\" id=\"1\">why?</user>".into(),
                }],
            ),
        ];
        assert!(needs_self_context(&non_chat_reply));

        // Once <vivy_self> is present in Context or Text, it's not fresh.
        let with_self_ctx = vec![make_turn(
            Role::User,
            vec![StoredPart::Context {
                text: "<vivy_self>curious</vivy_self>".into(),
            }],
        )];
        assert!(!needs_self_context(&with_self_ctx));
    }

    #[test]
    fn follow_up_context_diffing_omits_identical_tags_and_reemits_on_change() {
        let make_turn = |text: &str| store::Turn {
            id: 1,
            parent_id: None,
            role: Role::User,
            author_id: 1,
            parts: vec![StoredPart::Context {
                text: text.to_string(),
            }],
            provider: None,
            model: None,
            continuation_id: None,
            native_json: None,
            channel_id: 1,
            started_at: None,
            error: None,
            created_at: 0,
        };
        let t1 = "<vivy_self>curious</vivy_self>\n\
                  <vivy_mood>cozy</vivy_mood>\n\
                  <memory_files>\n/memories/a.md (1.0K)\n</memory_files>\n\
                  <asker_about path=\"/memories/users/1/about.md\">\nCherry\n</asker_about>";
        let chain = vec![make_turn(t1)];
        let prior = prior_context_tags(&chain);

        // Identical follow-up context omits all 3 tags completely.
        let identical = "<vivy_mood>cozy</vivy_mood>\n\
                         <memory_files>\n/memories/a.md (1.0K)\n</memory_files>\n\
                         <asker_about path=\"/memories/users/1/about.md\">\nCherry\n</asker_about>";
        assert!(diff_follow_up_context(vec![identical.to_string()], &prior).is_empty());

        // When only mood changes, only <vivy_mood> is emitted.
        let mood_changed = "<vivy_mood>sleepy</vivy_mood>\n\
                            <memory_files>\n/memories/a.md (1.0K)\n</memory_files>\n\
                            <asker_about path=\"/memories/users/1/about.md\">\nCherry\n</asker_about>";
        assert_eq!(
            diff_follow_up_context(vec![mood_changed.to_string()], &prior),
            vec!["<vivy_mood>sleepy</vivy_mood>"]
        );

        // Different asker in the chain is never treated as identical.
        let other_asker = "<vivy_mood>cozy</vivy_mood>\n\
                           <memory_files>\n/memories/a.md (1.0K)\n</memory_files>\n\
                           <asker_about path=\"/memories/users/2/about.md\">\nBob\n</asker_about>";
        assert_eq!(
            diff_follow_up_context(vec![other_asker.to_string()], &prior),
            vec!["<asker_about path=\"/memories/users/2/about.md\">\nBob\n</asker_about>"]
        );
    }

    #[test]
    fn chat_tool_concurrency_classifies_read_only_and_mutating_tools() {
        use serde_json::json;
        let chat = Chat::default();
        for ro in [
            "get_current_time",
            "get_channel_info",
            "list_channels",
            "get_user_info",
            "get_pinned_messages",
            "list_server_events",
            "get_message",
            "list_server_emoji",
            avatar::TOOL,
            look_back::TOOL,
            "search_messages",
            "read_recent_messages",
        ] {
            assert_eq!(
                chat.tool_concurrency(ro, &json!({})),
                ToolConcurrency::ReadOnly
            );
        }
        assert_eq!(
            chat.tool_concurrency(blocklist::TOOL, &json!({"action": "list"})),
            ToolConcurrency::ReadOnly
        );
        assert_eq!(
            chat.tool_concurrency(blocklist::TOOL, &json!({"action": "add"})),
            ToolConcurrency::Mutating
        );
        assert_eq!(
            chat.tool_concurrency(blocklist::TOOL, &json!({})),
            ToolConcurrency::Mutating
        );
        for mutating in [react::TOOL, edit::TOOL, poll::TOOL, emoji::DESCRIBE_TOOL] {
            assert_eq!(
                chat.tool_concurrency(mutating, &json!({})),
                ToolConcurrency::Mutating
            );
        }
        assert_eq!(
            chat.dynamic_tool_status(edit::TOOL, &json!({"action": "delete"})),
            Some("🗑️ Deleting my message…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(edit::TOOL, &json!({"action": "redo"})),
            Some("🔄 Redoing my message…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(edit::TOOL, &json!({"spoiler_attachments": true})),
            Some("🫣 Spoilering attachment…".to_string())
        );
        assert_eq!(
            chat.dynamic_tool_status(edit::TOOL, &json!({"content": "||spoiler||"})),
            Some("✏️ Editing my message…".to_string())
        );
    }
}
