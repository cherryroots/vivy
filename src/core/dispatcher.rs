//! Routes Discord events to features.
//!
//! - A message that mentions the bot goes to the feature with the longest matching mention
//!   prefix ("remind me" beats "remind"). An empty prefix matches everything, so a feature
//!   that declares `""` (chat) gets every mention nobody else claimed, and every mention a
//!   feature passed on ([`Mention::PassOn`]).
//! - Every message also goes to every feature's `on_message`, and every reaction to
//!   `on_reaction_add`.
//! - Buttons, select menus and modals have IDs like `reminders:snooze:12:10`. The part before
//!   the first `:` picks the feature; the rest is passed to it.
//! - Slash commands go to the feature that declared them (see `core::interaction`), only
//!   where that feature is allowed. Autocomplete requests go to the command's suggester.
//!
//! Each handler runs in its own task, inside a tracing span that names the feature, server,
//! channel and message. If it fails, the error is logged and the user gets a short reply.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::{Instrument as _, Span, debug, error, info, info_span, warn};
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::gateway::GatewayReaction;
use twilight_model::gateway::event::Event;

use super::errors::{is_user_error, user_error, user_message};
use super::feature::EventInterests;
use super::interaction::{
    self, CommandCtx, ComponentInteraction, FeatureCommand, ModalInteraction, Respond as _,
    Response,
};
use super::{BotCtx, Error, Feature, Mention, Result};
use crate::util::discord::{
    ChannelId, Draft, GuildId, InteractionId, Message, MessageId, UserId, mentions_user, no_pings,
};

/// Called for every gateway event, after the cache has seen it.
pub fn handle_event(bot: &BotCtx, event: Event) {
    match event {
        Event::MessageCreate(msg) => on_message(bot, msg.0),
        Event::ReactionAdd(reaction) => on_reaction_add(bot, reaction.0),
        Event::MessageUpdate(msg) => on_message_edit(bot, msg.0),
        Event::MessageDelete(event) => {
            on_messages_deleted(bot, event.guild_id, event.channel_id, vec![event.id])
        }
        Event::MessageDeleteBulk(event) => {
            on_messages_deleted(bot, event.guild_id, event.channel_id, event.ids)
        }
        Event::InteractionCreate(interaction) => on_interaction(bot, interaction.0),
        Event::Ready(_) => {
            // The first Ready is the start itself; later ones are full reconnects, which
            // `main.rs` logs.
            static SEEN: AtomicBool = AtomicBool::new(false);
            if !SEEN.swap(true, Ordering::Relaxed) {
                // The config is read before logging starts, so its warnings wait until now.
                let names: Vec<&str> = bot.features.iter().map(|f| f.name()).collect();
                for warning in bot.config.startup_warnings(&names) {
                    warn!(target: "config", "{warning}");
                }
            }
        }
        _ => {}
    }
}

fn on_message(bot: &BotCtx, msg: Message) {
    if msg.author.bot {
        return;
    }
    let msg = Arc::new(msg);
    if bot.needs_thread_parent_lookup(msg.guild_id, msg.channel_id, None) {
        let bot = bot.clone();
        bot.tasks.clone().spawn(async move {
            let parent = bot
                .resolve_thread_parent_async(msg.guild_id, msg.channel_id, None)
                .await;
            dispatch_message(&bot, msg, parent);
        });
    } else {
        let parent = bot.thread_parent(msg.guild_id, msg.channel_id);
        dispatch_message(bot, msg, parent);
    }
}

fn dispatch_message(bot: &BotCtx, msg: Arc<Message>, parent: Option<ChannelId>) {
    let allowed = enabled_features_with_parent(bot, msg.guild_id, msg.channel_id, parent);

    for feature in allowed
        .iter()
        .filter(|f| f.interests().contains(EventInterests::MESSAGES))
    {
        let (bot2, feature, msg2) = (bot.clone(), feature.clone(), msg.clone());
        run(
            bot,
            feature.name(),
            message_span(feature.name(), &msg),
            ReplyTo::Nobody,
            async move { feature.on_message(&bot2, &msg2).await },
        );
    }

    if !mentions_user(&msg, bot.bot_id) && !is_voice_message_for_bot(&msg, bot.bot_id) {
        return;
    }
    let text = strip_mentions(&msg.content, bot.bot_id);
    // Only features that are on here can claim a mention, so a turned-off feature's
    // prefix ("remind me ...") falls through to chat instead of getting no answer.
    let Some((feature, rest)) = route_mention(&allowed, &text) else {
        debug!("no feature claimed the mention {text:?}");
        return;
    };
    // Chat, which gets the mentions a feature passes on.
    let fallback = allowed
        .iter()
        .find(|f| f.mention_prefixes().contains(&"") && f.name() != feature.name())
        .cloned();
    let (bot2, feature2, msg2, rest) =
        (bot.clone(), feature.clone(), msg.clone(), rest.to_string());
    run(
        bot,
        feature.name(),
        message_span(feature.name(), &msg),
        ReplyTo::Message(msg.channel_id, msg.id),
        async move {
            if feature2.on_mention(&bot2, &msg2, &rest).await? == Mention::Handled {
                return Ok(());
            }
            let Some(fallback) = fallback else {
                // Chat is off here, so nobody else can answer it.
                return Err(user_error("Sorry, I couldn't make sense of that."));
            };
            info!(
                "{} passed the mention on to {}",
                feature2.name(),
                fallback.name()
            );
            // The whole text, prefix included: "remind me what the movie was called".
            fallback
                .on_mention(&bot2, &msg2, &text)
                .instrument(message_span(fallback.name(), &msg2))
                .await?;
            Ok(())
        },
    );
}

fn on_reaction_add(bot: &BotCtx, reaction: GatewayReaction) {
    if reaction.user_id == bot.bot_id {
        return;
    }
    let reaction = Arc::new(reaction);
    if bot.needs_thread_parent_lookup(reaction.guild_id, reaction.channel_id, None) {
        let bot = bot.clone();
        bot.tasks.clone().spawn(async move {
            let parent = bot
                .resolve_thread_parent_async(reaction.guild_id, reaction.channel_id, None)
                .await;
            dispatch_reaction_add(&bot, reaction, parent);
        });
    } else {
        let parent = bot.thread_parent(reaction.guild_id, reaction.channel_id);
        dispatch_reaction_add(bot, reaction, parent);
    }
}

fn dispatch_reaction_add(bot: &BotCtx, reaction: Arc<GatewayReaction>, parent: Option<ChannelId>) {
    for feature in bot.features.iter().filter(|f| {
        f.interests().contains(EventInterests::REACTIONS)
            && bot
                .gate(f.name())
                .allows(reaction.guild_id, reaction.channel_id, parent)
    }) {
        let span = info_span!(
            "reaction",
            feature = feature.name(),
            guild = reaction.guild_id.map(|g| g.get()),
            channel = reaction.channel_id.get(),
            message_id = reaction.message_id.get(),
            user = reaction.user_id.get(),
        );
        let (bot2, feature, reaction2) = (bot.clone(), feature.clone(), reaction.clone());
        run(bot, feature.name(), span, ReplyTo::Nobody, async move {
            feature.on_reaction_add(&bot2, &reaction2).await
        });
    }
}

fn on_message_edit(bot: &BotCtx, event: Message) {
    // The bot's own edits (streaming answers) come here too; nobody needs those.
    if event.author.bot {
        return;
    }
    let event = Arc::new(event);
    if bot.needs_thread_parent_lookup(event.guild_id, event.channel_id, None) {
        let bot = bot.clone();
        bot.tasks.clone().spawn(async move {
            let parent = bot
                .resolve_thread_parent_async(event.guild_id, event.channel_id, None)
                .await;
            dispatch_message_edit(&bot, event, parent);
        });
    } else {
        let parent = bot.thread_parent(event.guild_id, event.channel_id);
        dispatch_message_edit(bot, event, parent);
    }
}

fn dispatch_message_edit(bot: &BotCtx, event: Arc<Message>, parent: Option<ChannelId>) {
    for feature in bot.features.iter().filter(|f| {
        f.interests().contains(EventInterests::MESSAGE_EDITS)
            && bot
                .gate(f.name())
                .allows(event.guild_id, event.channel_id, parent)
    }) {
        let span = info_span!(
            "message_edit",
            feature = feature.name(),
            guild = event.guild_id.map(|g| g.get()),
            channel = event.channel_id.get(),
            message_id = event.id.get(),
        );
        let (bot2, feature, event2) = (bot.clone(), feature.clone(), event.clone());
        run(bot, feature.name(), span, ReplyTo::Nobody, async move {
            feature.on_message_edit(&bot2, &event2).await
        });
    }
}

fn on_messages_deleted(
    bot: &BotCtx,
    guild: Option<GuildId>,
    channel: ChannelId,
    messages: Vec<MessageId>,
) {
    let messages = Arc::new(messages);
    if bot.needs_thread_parent_lookup(guild, channel, None) {
        let bot = bot.clone();
        bot.tasks.clone().spawn(async move {
            let parent = bot.resolve_thread_parent_async(guild, channel, None).await;
            dispatch_messages_deleted(&bot, guild, channel, messages, parent);
        });
    } else {
        let parent = bot.thread_parent(guild, channel);
        dispatch_messages_deleted(bot, guild, channel, messages, parent);
    }
}

fn dispatch_messages_deleted(
    bot: &BotCtx,
    guild: Option<GuildId>,
    channel: ChannelId,
    messages: Arc<Vec<MessageId>>,
    parent: Option<ChannelId>,
) {
    for feature in bot.features.iter().filter(|f| {
        f.interests().contains(EventInterests::MESSAGE_DELETES)
            && bot.gate(f.name()).allows(guild, channel, parent)
    }) {
        let span = info_span!(
            "messages_deleted",
            feature = feature.name(),
            guild = guild.map(|g| g.get()),
            channel = channel.get(),
            count = messages.len(),
        );
        let (bot2, feature, messages2) = (bot.clone(), feature.clone(), messages.clone());
        run(bot, feature.name(), span, ReplyTo::Nobody, async move {
            feature
                .on_messages_deleted(&bot2, channel, &messages2)
                .await
        });
    }
}

fn on_interaction(bot: &BotCtx, interaction: Interaction) {
    match (&interaction.kind, &interaction.data) {
        (InteractionType::ApplicationCommand, Some(InteractionData::ApplicationCommand(_))) => {
            on_command(bot, interaction)
        }
        (
            InteractionType::ApplicationCommandAutocomplete,
            Some(InteractionData::ApplicationCommand(_)),
        ) => on_autocomplete(bot, interaction),
        (_, Some(InteractionData::MessageComponent(_))) => {
            if let Some(i) = ComponentInteraction::from_interaction(&interaction) {
                on_component(bot, i);
            }
        }
        (_, Some(InteractionData::ModalSubmit(_))) => {
            if let Some(i) = ModalInteraction::from_interaction(&interaction) {
                on_modal(bot, i);
            }
        }
        _ => {}
    }
}

/// The feature's command with this name.
fn find_command<'a>(bot: &'a BotCtx, name: &str) -> Option<&'a FeatureCommand> {
    bot.commands
        .iter()
        .find(|command| command.command.definition.name == name)
}

fn on_command(bot: &BotCtx, interaction: Interaction) {
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.clone() else {
        return;
    };
    let Some(author) = interaction::user_of(&interaction) else {
        warn!(id = %interaction.id, command = %data.name, "command interaction had no user");
        return;
    };
    let Some(channel_id) = interaction::channel_of(&interaction) else {
        warn!(id = %interaction.id, command = %data.name, "command interaction had no channel");
        return;
    };
    let ctx = CommandCtx::new(
        bot.clone(),
        Arc::new(interaction),
        Arc::new(*data),
        author,
        channel_id,
    );
    let Some(command) = find_command(bot, &ctx.data.name) else {
        warn!("no command is called /{}", ctx.data.name);
        return;
    };
    let feature = command.feature;
    let run = command.command.run;
    let span = info_span!(
        "command",
        feature,
        command = %ctx.data.name,
        guild = ctx.guild_id().map(|g| g.get()),
        channel = ctx.channel_id().get(),
        user = ctx.author_id().get(),
    );
    let bot2 = bot.clone();
    bot.tasks.spawn(
        async move {
            // A command is only allowed where its feature is.
            if !bot2
                .allows_with_parent_async(
                    feature,
                    ctx.guild_id(),
                    ctx.channel_id(),
                    ctx.thread_parent_id(),
                )
                .await
            {
                let draft = Draft::new().content(turned_off(feature)).ephemeral();
                if let Err(err) = ctx.send(draft).await {
                    warn!("couldn't say the command is turned off: {err:#}");
                }
                return;
            }
            if let Err(err) = run(ctx.clone()).await {
                let command = &ctx.data.name;
                if is_user_error(&err) {
                    debug!("/{command}: told the user: {err}");
                } else {
                    error!("/{command} failed: {err:#}");
                }
                let draft = Draft::new().content(user_message(&err)).ephemeral();
                if let Err(err) = ctx.send(draft).await {
                    warn!("couldn't tell the user what went wrong: {err:#}");
                }
            }
        }
        .instrument(span),
    );
}

fn on_autocomplete(bot: &BotCtx, interaction: Interaction) {
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.clone() else {
        return;
    };
    let Some(author) = interaction::user_of(&interaction) else {
        warn!(id = %interaction.id, command = %data.name, "autocomplete interaction had no user");
        return;
    };
    let Some(channel_id) = interaction::channel_of(&interaction) else {
        warn!(id = %interaction.id, command = %data.name, "autocomplete interaction had no channel");
        return;
    };
    let Some(command) = find_command(bot, &data.name) else {
        return;
    };
    let (Some(suggest), Some(typed)) = (command.command.autocomplete, interaction::typed(&data))
    else {
        return;
    };
    let feature = command.feature;
    let interaction = Arc::new(interaction);
    let ctx = CommandCtx::new(
        bot.clone(),
        interaction.clone(),
        Arc::new(*data),
        author,
        channel_id,
    );
    let bot2 = bot.clone();
    bot.tasks.spawn(async move {
        let choices = if !bot2
            .allows_with_parent_async(
                feature,
                ctx.guild_id(),
                ctx.channel_id(),
                ctx.thread_parent_id(),
            )
            .await
        {
            Vec::new()
        } else {
            match suggest(ctx, typed).await {
                Ok(choices) => choices,
                Err(err) => {
                    warn!("autocomplete failed: {err:#}");
                    Vec::new()
                }
            }
        };
        if let Err(err) = interaction::suggest(&bot2, &interaction, choices).await {
            debug!("couldn't send suggestions: {err:#}");
        }
    });
}

fn on_component(bot: &BotCtx, i: ComponentInteraction) {
    let reply = ReplyTo::Interaction {
        id: i.id,
        token: i.token.clone(),
    };
    let Some((feature, action)) = route_custom_id(bot, &i.custom_id) else {
        // Most likely a button on a message from voltgpt.
        spawn_tell_user(bot, reply, STALE);
        return;
    };
    let span = info_span!(
        "component",
        feature = feature.name(),
        guild = i.guild_id.map(|g| g.get()),
        channel = i.channel_id.get(),
        message_id = i.message.id.get(),
        user = i.user.id.get(),
        custom_id = %i.custom_id,
    );
    let (bot2, action) = (bot.clone(), action.to_string());
    if i.thread_parent_id.is_none()
        && bot.needs_thread_parent_lookup(i.guild_id, i.channel_id, Some(feature.name()))
    {
        run(bot, feature.name(), span, reply, async move {
            if !bot2
                .allows_with_parent_async(
                    feature.name(),
                    i.guild_id,
                    i.channel_id,
                    i.thread_parent_id,
                )
                .await
            {
                return Err(user_error(turned_off(feature.name())));
            }
            feature.on_component(&bot2, &i, &action).await
        });
        return;
    }
    if !bot.allows_with_parent(feature.name(), i.guild_id, i.channel_id, i.thread_parent_id) {
        spawn_tell_user(bot, reply, turned_off(feature.name()));
        return;
    }
    run(bot, feature.name(), span, reply, async move {
        feature.on_component(&bot2, &i, &action).await
    });
}

fn on_modal(bot: &BotCtx, i: ModalInteraction) {
    let reply = ReplyTo::Interaction {
        id: i.id,
        token: i.token.clone(),
    };
    let Some((feature, action)) = route_custom_id(bot, &i.custom_id) else {
        spawn_tell_user(bot, reply, STALE);
        return;
    };
    let span = info_span!(
        "modal",
        feature = feature.name(),
        guild = i.guild_id.map(|g| g.get()),
        channel = i.channel_id.get(),
        user = i.user.id.get(),
        custom_id = %i.custom_id,
    );
    let (bot2, action) = (bot.clone(), action.to_string());
    if i.thread_parent_id.is_none()
        && bot.needs_thread_parent_lookup(i.guild_id, i.channel_id, Some(feature.name()))
    {
        run(bot, feature.name(), span, reply, async move {
            if !bot2
                .allows_with_parent_async(
                    feature.name(),
                    i.guild_id,
                    i.channel_id,
                    i.thread_parent_id,
                )
                .await
            {
                return Err(user_error(turned_off(feature.name())));
            }
            feature.on_modal(&bot2, &i, &action).await
        });
        return;
    }
    if !bot.allows_with_parent(feature.name(), i.guild_id, i.channel_id, i.thread_parent_id) {
        spawn_tell_user(bot, reply, turned_off(feature.name()));
        return;
    }
    run(bot, feature.name(), span, reply, async move {
        feature.on_modal(&bot2, &i, &action).await
    });
}

/// Sends a one-off reply on `bot.tasks` so the shard event loop never waits on HTTP.
fn spawn_tell_user(bot: &BotCtx, reply: ReplyTo, text: impl Into<String>) {
    let bot = bot.clone();
    let text = text.into();
    bot.tasks.clone().spawn(async move {
        tell_user(&bot, &reply, &text).await;
    });
}

/// Delivers published [`super::BotEvent`]s to every enabled feature until shutdown.
pub fn spawn_bot_events(bot: &BotCtx) {
    let bot = bot.clone();
    let mut receiver = bot.events.subscribe();
    bot.tasks.clone().spawn(async move {
        loop {
            let event = tokio::select! {
                event = receiver.recv() => event,
                _ = bot.shutdown.cancelled() => break,
            };
            let event = match event {
                Ok(event) => Arc::new(event),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!("dropped {n} bot events because handlers were too slow");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            for feature in bot.features.iter().filter(|f| {
                f.interests().contains(EventInterests::BOT_EVENTS) && bot.gate(f.name()).enabled
            }) {
                let (bot2, feature, event) = (bot.clone(), feature.clone(), event.clone());
                let span = info_span!("bot_event", feature = feature.name(), event = ?event);
                run(&bot, feature.name(), span, ReplyTo::Nobody, async move {
                    feature.on_bot_event(&bot2, &event).await
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------------------
// Running handlers and reporting errors
// ---------------------------------------------------------------------------------------

const STALE: &str = "This button is from an older version of the bot and no longer works.";
/// "The wheel is turned off in this channel.": names the feature, so the person knows what.
fn turned_off(feature: &str) -> String {
    format!(
        "The {} is turned off in this channel.",
        feature.replace('_', " ")
    )
}

/// Where to tell the user that something went wrong.
enum ReplyTo {
    Nobody,
    Message(ChannelId, MessageId),
    /// A button, select menu or modal: its ID and token are all a response needs.
    Interaction {
        id: InteractionId,
        token: String,
    },
}

/// Runs a handler in its own task. A slow or failing handler never blocks the others, and
/// a panic ends only that task (the panic hook in `logging` logs it). The task is on the
/// shutdown tracker, so stopping the bot waits for it (up to 10 seconds) instead of cutting
/// off an answer or a database write halfway.
fn run<F>(bot: &BotCtx, feature: &'static str, span: Span, reply: ReplyTo, handler: F)
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let bot = bot.clone();
    let tasks = bot.tasks.clone();
    tasks.spawn(
        async move {
            if let Err(err) = handler.await {
                report(&bot, feature, &reply, &err).await;
            }
        }
        .instrument(span),
    );
}

async fn report(bot: &BotCtx, feature: &str, reply: &ReplyTo, err: &Error) {
    if is_user_error(err) {
        debug!("{feature}: told the user: {err}");
    } else {
        error!("failed: {err:#}");
    }
    tell_user(bot, reply, &user_message(err)).await;
}

/// Tells the user something: privately (ephemeral) for interactions, as a reply for
/// messages.
async fn tell_user(bot: &BotCtx, reply: &ReplyTo, text: &str) {
    // An interaction can only be responded to once. If the handler already did, follow up.
    let result = match reply {
        ReplyTo::Nobody => return,
        ReplyTo::Message(channel, id) => Draft::new()
            .content(text)
            .reply_to(*id)
            .allowed_mentions(no_pings())
            .send(&bot.http, *channel)
            .await
            .map(|_| ()),
        ReplyTo::Interaction { id, token } => {
            let handle = Handle(*id, token);
            let draft = Draft::new().content(text).ephemeral();
            match handle
                .create_response(bot, Response::Message(draft.clone()))
                .await
            {
                Ok(()) => Ok(()),
                Err(_) => handle.create_followup(bot, draft).await.map(|_| ()),
            }
        }
    };
    if let Err(err) = result {
        warn!("couldn't tell the user what went wrong: {err:#}");
    }
}

/// An interaction known only by its ID and token, which is all a response needs.
struct Handle<'a>(InteractionId, &'a str);

impl super::interaction::Respond for Handle<'_> {
    fn handle(&self) -> (InteractionId, &str) {
        (self.0, self.1)
    }
}

fn message_span(feature: &'static str, msg: &Message) -> Span {
    info_span!(
        "message",
        feature,
        guild = msg.guild_id.map(|g| g.get()),
        channel = msg.channel_id.get(),
        message_id = msg.id.get(),
        user = msg.author.id.get(),
    )
}

// ---------------------------------------------------------------------------------------
// Routing (pure functions, tested below)
// ---------------------------------------------------------------------------------------

/// The features allowed in this server and channel, using an already-resolved thread `parent`.
fn enabled_features_with_parent(
    bot: &BotCtx,
    guild: Option<GuildId>,
    channel: ChannelId,
    parent: Option<ChannelId>,
) -> Vec<Arc<dyn Feature>> {
    bot.features
        .iter()
        .filter(|f| bot.gate(f.name()).allows(guild, channel, parent))
        .cloned()
        .collect()
}

fn route_custom_id<'a>(bot: &BotCtx, custom_id: &'a str) -> Option<(Arc<dyn Feature>, &'a str)> {
    let (name, action) = custom_id.split_once(':')?;
    let feature = bot.features.iter().find(|f| f.name() == name)?;
    Some((feature.clone(), action))
}

/// Whether `msg` is a Discord voice message directed at the bot: either sent in a DM or
/// replying to one of the bot's messages. Voice messages have empty text, so people can't
/// type `@Vivy` in them.
pub fn is_voice_message_for_bot(msg: &Message, bot_id: UserId) -> bool {
    crate::util::media::is_voice_message(msg)
        && (msg.guild_id.is_none()
            || msg
                .referenced_message
                .as_ref()
                .is_some_and(|r| r.author.id == bot_id))
}

/// Removes the `<@bot>` or `<@!bot>` a message starts with, so "@Vivy remind me ..." routes
/// on "remind me". Mentions of her later in the text stay: in "stop being mean to @Vivy"
/// she is who the message is about, and chat shows them as "@Vivy".
pub fn strip_mentions(content: &str, bot: UserId) -> String {
    let bot_id = bot.get();
    let mut text = content.trim();
    while let Some(rest) = strip_leading_mention(text, bot_id) {
        text = rest.trim_start();
    }
    text.trim_end().to_string()
}

fn strip_leading_mention(text: &str, bot_id: u64) -> Option<&str> {
    let rest = text.strip_prefix("<@")?;
    let rest = rest.strip_prefix('!').unwrap_or(rest);
    let end = rest.bytes().position(|b| !b.is_ascii_digit())?;
    if end == 0 || rest.as_bytes()[end] != b'>' {
        return None;
    }
    if end > 1 && rest.starts_with('0') {
        return None;
    }
    let id: u64 = rest[..end].parse().ok()?;
    (id == bot_id).then_some(&rest[end + 1..])
}

/// Picks the feature whose mention prefix matches the start of `text`, and returns the text
/// after the prefix. The longest prefix wins.
pub fn route_mention<'f, 't>(
    features: &'f [Arc<dyn Feature>],
    text: &'t str,
) -> Option<(&'f Arc<dyn Feature>, &'t str)> {
    let mut best: Option<(&Arc<dyn Feature>, usize, &str)> = None;
    for feature in features {
        for prefix in feature.mention_prefixes() {
            if let Some(rest) = strip_prefix_word(text, prefix)
                && best.is_none_or(|(_, len, _)| prefix.len() > len)
            {
                best = Some((feature, prefix.len(), rest));
            }
        }
    }
    best.map(|(feature, _, rest)| (feature, rest))
}

/// `strip_prefix` that ignores case and only matches whole words: "remind" matches
/// "remind me" and "Remind", but not "reminders".
fn strip_prefix_word<'t>(text: &'t str, prefix: &str) -> Option<&'t str> {
    if prefix.is_empty() {
        return Some(text);
    }
    let head = text.get(..prefix.len())?;
    let rest = &text[prefix.len()..];
    if head.eq_ignore_ascii_case(prefix)
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        Some(rest.trim_start())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    struct Prefixes(&'static str, &'static [&'static str]);

    #[async_trait]
    impl Feature for Prefixes {
        fn name(&self) -> &'static str {
            self.0
        }
        fn mention_prefixes(&self) -> &'static [&'static str] {
            self.1
        }
    }

    fn features() -> Vec<Arc<dyn Feature>> {
        vec![
            Arc::new(Prefixes("reminders", &["remind", "remind me", "reminder"])),
            Arc::new(Prefixes("chat", &[""])),
        ]
    }

    fn route(text: &str) -> (&'static str, String) {
        let features = features();
        let (feature, rest) = route_mention(&features, text).unwrap();
        (feature.name(), rest.to_string())
    }

    // Ported from voltgpt's TestTrigger.
    #[test]
    fn mention_routing() {
        assert_eq!(
            route("remind me in 2h do the thing"),
            ("reminders", "in 2h do the thing".into())
        );
        assert_eq!(
            route("reminder in 30m meeting"),
            ("reminders", "in 30m meeting".into())
        );
        assert_eq!(
            route("remind in 1h call dad"),
            ("reminders", "in 1h call dad".into())
        );
        assert_eq!(
            route("REMIND ME in 2h uppercase"),
            ("reminders", "in 2h uppercase".into())
        );
        assert_eq!(
            route("Reminder in 1h mixed case"),
            ("reminders", "in 1h mixed case".into())
        );
        assert_eq!(route("what time is it"), ("chat", "what time is it".into()));
        assert_eq!(
            route("remindme no space"),
            ("chat", "remindme no space".into())
        );
        assert_eq!(
            route("reminders are great"),
            ("chat", "reminders are great".into())
        );
        assert_eq!(route(""), ("chat", "".into()));
    }

    #[test]
    fn no_fallback_without_empty_prefix() {
        let features: Vec<Arc<dyn Feature>> = vec![Arc::new(Prefixes("reminders", &["remind"]))];
        assert!(route_mention(&features, "hello").is_none());
    }

    #[test]
    fn mention_stripping() {
        let bot = UserId::new(42);
        assert_eq!(strip_mentions("<@42> remind me", bot), "remind me");
        assert_eq!(strip_mentions("  <@!42>  hi <@7>", bot), "hi <@7>");
        assert_eq!(strip_mentions("<@42> <@42> hi", bot), "hi");
        assert_eq!(
            strip_mentions("stop being mean to <@42>", bot),
            "stop being mean to <@42>"
        );
        assert_eq!(strip_mentions("<@42> is <@42> ok?", bot), "is <@42> ok?");
        assert_eq!(strip_mentions("<@42>", bot), "");
        assert_eq!(strip_mentions("<@!42>   ", bot), "");
        assert_eq!(strip_mentions("<@042> hi", bot), "<@042> hi");
        assert_eq!(strip_mentions("<@42 hi", bot), "<@42 hi");
        assert_eq!(
            strip_mentions("<@9999999999999999999999999> hi", bot),
            "<@9999999999999999999999999> hi"
        );
        assert_eq!(strip_mentions("<@42> 😀", bot), "😀");
    }

    #[test]
    fn voice_message_routing_for_bot() {
        use serde_json::json;
        use twilight_model::channel::message::MessageFlags;

        let bot = UserId::new(42);
        let voice_bits = MessageFlags::IS_VOICE_MESSAGE.bits();

        // Voice message replying to Vivy with empty content (even without reply ping).
        let reply_to_vivy = crate::util::discord::test_message(json!({
            "content": "",
            "guild_id": "100",
            "flags": voice_bits,
            "referenced_message": {
                "id": "9",
                "channel_id": "2",
                "author": {"id": "42", "username": "Vivy", "discriminator": "0000", "bot": true},
                "content": "hello",
                "timestamp": "2026-10-01T00:00:00.000000+00:00",
                "tts": false,
                "mention_everyone": false,
                "mentions": [],
                "mention_roles": [],
                "attachments": [],
                "embeds": [],
                "pinned": false,
                "type": 0
            }
        }));
        assert!(is_voice_message_for_bot(&reply_to_vivy, bot));

        // Voice message in a DM with Vivy (no guild_id, no mention, empty content).
        let dm_voice = crate::util::discord::test_message(json!({
            "content": "",
            "flags": voice_bits,
        }));
        assert!(is_voice_message_for_bot(&dm_voice, bot));

        // Voice message in a server not replying to Vivy is ignored.
        let guild_voice = crate::util::discord::test_message(json!({
            "content": "",
            "guild_id": "100",
            "flags": voice_bits,
        }));
        assert!(!is_voice_message_for_bot(&guild_voice, bot));

        // Regular (non-voice) message in a DM without mention is not matched here.
        let dm_text = crate::util::discord::test_message(json!({ "content": "hi" }));
        assert!(!is_voice_message_for_bot(&dm_text, bot));
    }
}
