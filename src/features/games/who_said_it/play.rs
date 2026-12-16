//! Running games: `/games whosaidit` starts one in its channel, a task posts each question and
//! its answer, and button presses are recorded as they come in.
//!
//! The games running now are kept in [`GAMES`], by channel, so a button press can find its
//! game and a channel never has two at once. Nothing is saved: a restart ends the game.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::Notify;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::application::interaction::InteractionChannel;

use super::game::{Game, Pick, make_rounds};
use super::{stats, ui};
use crate::core::events::BotEvent;
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::features::games::quotes;
use crate::features::games::sources::{self, From};
use crate::util::discord::{ChannelId, Draft, GuildId, UserId, get_channel, member_name, no_pings};

/// A game being played.
struct Running {
    /// Tells this game's buttons from an older game's in the same channel.
    id: u32,
    guild: GuildId,
    host: UserId,
    game: Mutex<Game>,
    /// Which round was posted and when, for how long each answer took.
    asked_at: Mutex<(usize, Instant)>,
    /// Wakes the round loop when the host/admin clicks `⏹️ Stop`.
    stop: Notify,
    stopped_by: Mutex<Option<u64>>,
}

/// Parameters remembered per channel so `🔁 Play Again` starts a matching rematch.
#[derive(Clone)]
struct ReplayConfig {
    guild: GuildId,
    questions: Option<i64>,
    source_channel: Option<ChannelId>,
    whole_server: bool,
    years: Option<i64>,
}

/// The channels with a game: `None` while its quotes are being read, so a second
/// `/games whosaidit` can't start another one meanwhile.
static GAMES: LazyLock<Mutex<HashMap<ChannelId, Option<Arc<Running>>>>> =
    LazyLock::new(Mutex::default);

/// Last game settings per channel for the `🔁 Play Again` button.
static LAST_CONFIGS: LazyLock<Mutex<HashMap<ChannelId, ReplayConfig>>> =
    LazyLock::new(Mutex::default);

/// Takes the channel off [`GAMES`] when dropped, however the game ends.
struct Leave(ChannelId);

impl Drop for Leave {
    fn drop(&mut self) {
        GAMES.lock().unwrap().remove(&self.0);
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "whosaidit",
    desc = "Guess who wrote old messages from this channel, another one, or the whole server"
)]
pub struct WhoSaidIt {
    /// How many questions (default 10)
    #[command(min_value = 1, max_value = 20)]
    questions: Option<i64>,
    /// Take quotes from this channel instead (everyone must be able to read it)
    #[command(channel_types = "guild_text guild_announcement public_thread announcement_thread")]
    channel: Option<InteractionChannel>,
    /// Take quotes from every channel everyone can read
    whole_server: Option<bool>,
    /// How many years back quotes can come from (default: 1 year)
    #[command(min_value = 1, max_value = 20)]
    years: Option<i64>,
}

/// `/games whosaidit`
pub async fn who_said_it(ctx: &CommandCtx, args: WhoSaidIt) -> Result<()> {
    let WhoSaidIt {
        questions,
        channel,
        whole_server,
        years,
    } = args;
    let guild = ctx
        .guild_id()
        .ok_or_else(|| user_error("Who said it? only works in a server."))?;
    let here = ctx.channel_id();
    let bot = ctx.bot.clone();
    let mut settings = bot
        .config
        .feature::<crate::features::games::Settings>("games")?
        .who_said_it;
    if let Some(years) = years {
        settings.lookback_days = years * 365;
    }
    let source_channel = channel.as_ref().map(|c| c.id);
    let whole = whole_server.unwrap_or(false);
    let from = match (channel, whole) {
        (Some(_), true) => {
            return Err(user_error("Pick a channel or the whole server, not both."));
        }
        (Some(picked), false) => {
            // The command only says the channel's name and type; the cache (or Discord, for
            // an archived thread) has who may read it.
            let channel = match bot.cache.channel(picked.id) {
                Some(cached) => cached.clone(),
                None => get_channel(&bot.http, picked.id).await?,
            };
            From::Channel(Box::new(channel))
        }
        (None, true) => From::Server,
        (None, false) => From::Here,
    };
    let what = match &from {
        From::Here => "this channel's history".to_string(),
        From::Channel(c) if c.id == here => "this channel's history".to_string(),
        From::Channel(c) => format!("<#{}>", c.id),
        From::Server => "the whole server".to_string(),
    };
    if bot.cache.guild(guild).is_none() {
        return Err(user_error(
            "I don't know this server yet. Try again in a minute.",
        ));
    }
    let sources = sources::pick(&bot, guild, here, from)?;
    let channel = here;
    {
        let mut games = GAMES.lock().unwrap_or_else(|e| e.into_inner());
        if games.contains_key(&channel) {
            return Err(user_error("A game is already running in this channel."));
        }
        games.insert(channel, None);
    }
    LAST_CONFIGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            here,
            ReplayConfig {
                guild,
                questions,
                source_channel,
                whole_server: whole,
                years,
            },
        );
    let leave = Leave(channel);

    let reply = ctx
        .say(format!("🗨️ **Who said it?** Digging through {what}…"))
        .await?;
    let count = questions
        .map_or(settings.rounds, |questions| questions as usize)
        .clamp(1, 20);
    let rules = settings.quote_rules();
    let rounds = match quotes::load(&bot, guild, &sources, &rules).await {
        Ok((quotes, people)) => make_rounds(quotes, &people, count, |list| {
            fastrand::shuffle(list);
        }),
        Err(err) => {
            warn!("couldn't read quotes for Who said it?: {err:#}");
            Vec::new()
        }
    };
    if rounds.is_empty() {
        let text = format!(
            "🗨️ **Who said it?** There isn't enough chatter in {what} to play. Try a busier \
             channel."
        );
        reply.edit(ctx, Draft::new().content(text)).await?;
        return Ok(());
    }
    let mut rounds = rounds;
    let mut choices: Vec<_> = rounds
        .iter_mut()
        .flat_map(|round| &mut round.choices)
        .collect();
    quotes::use_nicknames(&bot, guild, &mut choices).await;

    let text = format!(
        "🗨️ **Who said it?** {} questions from {what}{}, {} seconds each. \
         Press who you think wrote it. Faster right answers score more.",
        rounds.len(),
        match years {
            Some(1) => " (the last year)".to_string(),
            Some(years) => format!(" (the last {years} years)"),
            None => String::new(),
        },
        settings.answer_seconds.max(5)
    );
    reply.edit(ctx, Draft::new().content(text)).await?;

    let running = Arc::new(Running {
        id: fastrand::u32(..),
        guild,
        host: ctx.author_id(),
        game: Mutex::new(Game::new(rounds, settings.answer_seconds)),
        asked_at: Mutex::new((0, Instant::now())),
        stop: Notify::new(),
        stopped_by: Mutex::new(None),
    });
    GAMES.lock().unwrap().insert(channel, Some(running.clone()));
    info!("Who said it? started with {count} questions");
    let answer_for = Duration::from_secs(settings.answer_seconds.max(5));
    let between = Duration::from_secs(settings.pause_seconds);
    bot.tasks.clone().spawn(async move {
        play(&bot, channel, &running, answer_for, between).await;
        drop(leave);
    });
    Ok(())
}

/// Posts each question, waits `answer_for`, shows its answer, pauses `between`, and at the
/// end posts the scores.
async fn play(
    bot: &BotCtx,
    channel: ChannelId,
    running: &Running,
    answer_for: Duration,
    between: Duration,
) {
    // Rounds in a row that nobody answered. Two and the game stops.
    let mut unanswered = 0;
    loop {
        let ends_at = Utc::now().timestamp() + answer_for.as_secs() as i64;
        let (index, total, question) = {
            let game = running.game.lock().unwrap();
            let Some((index, round)) = game.round() else {
                break;
            };
            let (embed, buttons) = ui::question(running.id, index, game.total(), round, ends_at);
            (
                index,
                game.total(),
                Draft::new().embed(embed).components(buttons),
            )
        };
        // Reset before sending so a fast click that arrives before the HTTP reply isn't
        // measured against the previous round's timestamp (which would strip its speed bonus).
        *running.asked_at.lock().unwrap() = (index, Instant::now());
        let message = match question.send(&bot.http, channel).await {
            Ok(message) => message,
            Err(err) => {
                warn!("couldn't post a Who said it? question: {err}");
                break;
            }
        };
        if running.game.lock().unwrap().answers() == 0 {
            *running.asked_at.lock().unwrap() = (index, Instant::now());
        }

        tokio::select! {
            () = bot.shutdown.cancelled() => break,
            () = running.stop.notified() => {}
            () = tokio::time::sleep(answer_for) => {}
        }

        let (answer, answers, more) = {
            let mut game = running.game.lock().unwrap();
            let answers = game.answers();
            let outcome = game.close_round();
            let standings = game.standings();
            let Some((_, round)) = game.round() else {
                break;
            };
            let (embed, buttons) =
                ui::answer(running.id, index, total, round, &outcome, &standings);
            let more = game.next_round();
            (Draft::new().embed(embed).components(buttons), answers, more)
        };
        if let Err(err) = answer.edit(&bot.http, channel, message.id).await {
            warn!("couldn't show a Who said it? answer: {err}");
        }

        if running.stopped_by.lock().unwrap().is_some() {
            break;
        }
        unanswered = if answers == 0 { unanswered + 1 } else { 0 };
        if unanswered >= 2 || !more {
            break;
        }
        tokio::select! {
            () = bot.shutdown.cancelled() => break,
            () = running.stop.notified() => break,
            () = tokio::time::sleep(between) => {}
        }
        if running.stopped_by.lock().unwrap().is_some() {
            break;
        }
    }

    if bot.shutdown.is_cancelled() {
        return;
    }
    let (standings, player_results, rounds_played) = {
        let game = running.game.lock().unwrap();
        (
            game.standings(),
            game.player_results(),
            game.rounds_played(),
        )
    };
    let stopped_by = *running.stopped_by.lock().unwrap();
    let early_note = if let Some(uid) = stopped_by {
        Some(format!("Stopped early by <@{uid}>."))
    } else if unanswered >= 2 {
        Some("Nobody answered twice in a row, so I stopped there.".to_string())
    } else {
        None
    };
    let (embed, rows) = ui::scores(&standings, early_note.as_deref());
    if let Err(err) = Draft::new()
        .embed(embed)
        .components(rows)
        .allowed_mentions(no_pings())
        .send(&bot.http, channel)
        .await
    {
        warn!("couldn't post the Who said it? scores: {err}");
    }
    if !player_results.is_empty() && rounds_played > 0 {
        let guild_id = running.guild.get();
        let channel_id = channel.get();
        let db_rows: Vec<(u64, u32, u32)> = player_results
            .iter()
            .map(|&(uid, _, score, correct)| (uid, score, correct))
            .collect();
        let saved = bot
            .db
            .call(move |conn| {
                Ok(stats::record(
                    conn,
                    guild_id,
                    channel_id,
                    rounds_played,
                    &db_rows,
                )?)
            })
            .await;
        match saved {
            Ok(true) => {
                if let Some(summary) = format_highlight(&player_results, rounds_played) {
                    bot.publish(BotEvent::GameFinished {
                        guild_id: running.guild,
                        game: "Who Said It?",
                        summary,
                    });
                }
            }
            Ok(false) => {}
            Err(err) => warn!("couldn't save Who Said It? stats: {err:#}"),
        }
    }
    info!("Who said it? ended with {} players", standings.len());
}

/// Starts a fresh Who Said It game in `channel` from a remembered [`ReplayConfig`].
async fn start_replay(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    cfg: ReplayConfig,
) -> Result<()> {
    let channel = interaction.channel_id;
    let mut settings = bot
        .config
        .feature::<crate::features::games::Settings>("games")?
        .who_said_it;
    if let Some(years) = cfg.years {
        settings.lookback_days = years * 365;
    }
    let from = if cfg.whole_server {
        From::Server
    } else if let Some(ch_id) = cfg.source_channel {
        let ch = match bot.cache.channel(ch_id) {
            Some(cached) => cached.clone(),
            None => get_channel(&bot.http, ch_id).await?,
        };
        From::Channel(Box::new(ch))
    } else {
        From::Here
    };
    let what = match &from {
        From::Here => "this channel's history".to_string(),
        From::Channel(c) if c.id == channel => "this channel's history".to_string(),
        From::Channel(c) => format!("<#{}>", c.id),
        From::Server => "the whole server".to_string(),
    };
    if bot.cache.guild(cfg.guild).is_none() {
        return Err(user_error(
            "I don't know this server yet. Try again in a minute.",
        ));
    }
    let sources = sources::pick(bot, cfg.guild, channel, from)?;
    {
        let mut games = GAMES.lock().unwrap();
        if games.contains_key(&channel) {
            return Err(user_error("A game is already running in this channel."));
        }
        games.insert(channel, None);
    }
    let leave = Leave(channel);

    // Strip the Play Again button from the previous scores card so it can't be double-clicked.
    interaction
        .create_response(
            bot,
            Response::UpdateMessage(Draft::new().components(Vec::new())),
        )
        .await?;
    let intro_msg = Draft::new()
        .content(format!("🗨️ **Who said it?** Digging through {what}…"))
        .send(&bot.http, channel)
        .await?;

    let count = cfg
        .questions
        .map_or(settings.rounds, |q| q as usize)
        .clamp(1, 20);
    let rules = settings.quote_rules();
    let rounds = match quotes::load(bot, cfg.guild, &sources, &rules).await {
        Ok((quotes, people)) => make_rounds(quotes, &people, count, |list| {
            fastrand::shuffle(list);
        }),
        Err(err) => {
            warn!("couldn't read quotes for Who said it? replay: {err:#}");
            Vec::new()
        }
    };
    if rounds.is_empty() {
        let text = format!(
            "🗨️ **Who said it?** There isn't enough chatter in {what} to play. Try a busier channel."
        );
        let _ = Draft::new()
            .content(text)
            .edit(&bot.http, channel, intro_msg.id)
            .await;
        return Ok(());
    }
    let mut rounds = rounds;
    let mut choices: Vec<_> = rounds
        .iter_mut()
        .flat_map(|round| &mut round.choices)
        .collect();
    quotes::use_nicknames(bot, cfg.guild, &mut choices).await;

    let text = format!(
        "🗨️ **Who said it?** {} questions from {what}{}, {} seconds each. \
         Press who you think wrote it. Faster right answers score more.",
        rounds.len(),
        match cfg.years {
            Some(1) => " (the last year)".to_string(),
            Some(years) => format!(" (the last {years} years)"),
            None => String::new(),
        },
        settings.answer_seconds.max(5)
    );
    let _ = Draft::new()
        .content(text)
        .edit(&bot.http, channel, intro_msg.id)
        .await;

    let running = Arc::new(Running {
        id: fastrand::u32(..),
        guild: cfg.guild,
        host: interaction.user.id,
        game: Mutex::new(Game::new(rounds, settings.answer_seconds)),
        asked_at: Mutex::new((0, Instant::now())),
        stop: Notify::new(),
        stopped_by: Mutex::new(None),
    });
    GAMES.lock().unwrap().insert(channel, Some(running.clone()));
    info!("Who said it? replayed with {count} questions");
    let answer_for = Duration::from_secs(settings.answer_seconds.max(5));
    let between = Duration::from_secs(settings.pause_seconds);
    let bot = bot.clone();
    bot.tasks.clone().spawn(async move {
        play(&bot, channel, &running, answer_for, between).await;
        drop(leave);
    });
    Ok(())
}

/// A button press: records an answer, stops an active game, or replays with the last settings.
pub async fn on_component(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some(parsed) = ui::parse_action(action) else {
        return Ok(());
    };
    match parsed {
        ui::Action::Replay => {
            let cfg = LAST_CONFIGS
                .lock()
                .unwrap()
                .get(&interaction.channel_id)
                .cloned()
                .or_else(|| {
                    interaction.guild_id.map(|guild| ReplayConfig {
                        guild,
                        questions: None,
                        source_channel: None,
                        whole_server: false,
                        years: None,
                    })
                });
            let Some(cfg) = cfg else {
                return Err(user_error("Who said it? only works in a server."));
            };
            start_replay(bot, interaction, cfg).await
        }
        ui::Action::Stop(id) => {
            let running = GAMES
                .lock()
                .unwrap()
                .get(&interaction.channel_id)
                .cloned()
                .flatten()
                .filter(|r| r.id == id);
            let Some(running) = running else {
                let response = Draft::new()
                    .content("This game is already over.")
                    .ephemeral();
                return interaction
                    .create_response(bot, Response::Message(response))
                    .await;
            };
            if interaction.user.id != running.host && !bot.can_admin(interaction.user.id) {
                let response = Draft::new()
                    .content("Only the host or an admin can stop this game.")
                    .ephemeral();
                return interaction
                    .create_response(bot, Response::Message(response))
                    .await;
            }
            interaction
                .create_response(bot, Response::Message(ui::stop_confirm_card(id)))
                .await
        }
        ui::Action::StopCancel => {
            interaction
                .create_response(
                    bot,
                    Response::UpdateMessage(
                        Draft::new()
                            .content("Game continues!")
                            .components(Vec::new()),
                    ),
                )
                .await
        }
        ui::Action::StopConfirm(id) => {
            let running = GAMES
                .lock()
                .unwrap()
                .get(&interaction.channel_id)
                .cloned()
                .flatten()
                .filter(|r| r.id == id);
            let Some(running) = running else {
                return interaction
                    .create_response(
                        bot,
                        Response::UpdateMessage(
                            Draft::new()
                                .content("This game is already over.")
                                .components(Vec::new()),
                        ),
                    )
                    .await;
            };
            if interaction.user.id != running.host && !bot.can_admin(interaction.user.id) {
                return interaction
                    .create_response(
                        bot,
                        Response::UpdateMessage(
                            Draft::new()
                                .content("Only the host or an admin can stop this game.")
                                .components(Vec::new()),
                        ),
                    )
                    .await;
            }
            *running.stopped_by.lock().unwrap() = Some(interaction.user.id.get());
            running.stop.notify_one();
            interaction
                .create_response(
                    bot,
                    Response::UpdateMessage(
                        Draft::new()
                            .content("⏹️ Stopping the game and tallying scores…")
                            .components(Vec::new()),
                    ),
                )
                .await
        }
        ui::Action::Pick {
            game: id,
            round,
            person: choice,
        } => {
            let running = GAMES
                .lock()
                .unwrap()
                .get(&interaction.channel_id)
                .cloned()
                .flatten()
                .filter(|r| r.id == id);
            let player = interaction.user.id.get();
            let nick = interaction.member.as_ref().and_then(|m| m.nick.as_deref());
            let name = member_name(nick, &interaction.user).to_string();

            let text = match running {
                None => "This game is over.".to_string(),
                Some(running) => {
                    let took = elapsed_for_round(&running.asked_at.lock().unwrap(), round);
                    let mut game = running.game.lock().unwrap();
                    let result = game.pick(round, player, &name, choice, took);
                    let name_of = |id: u64| {
                        game.round()
                            .and_then(|(_, r)| r.choices.iter().find(|c| c.id == id))
                            .map_or_else(String::new, |c| c.name.clone())
                    };
                    match result {
                        Pick::Locked => format!("Locked in: **{}**.", name_of(choice)),
                        Pick::Already(earlier) => {
                            format!("You already picked **{}**.", name_of(earlier))
                        }
                        Pick::TooLate => "Too late, that question is over.".to_string(),
                    }
                }
            };
            let response = Draft::new().content(text).ephemeral();
            interaction
                .create_response(bot, Response::Message(response))
                .await
        }
    }
}

/// Summarizes a finished Who Said It? match for server game highlights.
fn format_highlight(results: &[(u64, String, u32, u32)], rounds: usize) -> Option<String> {
    let top_score = results.first().map(|r| r.2)?;
    if top_score == 0 {
        return None;
    }
    let winners: Vec<&str> = results
        .iter()
        .take_while(|r| r.2 == top_score)
        .map(|r| r.1.as_str())
        .collect();
    let players = results.len();
    if winners.len() == 1 {
        Some(format!(
            "{} won Who Said It? with {top_score} pts ({players} players, {rounds} rounds)",
            winners[0],
        ))
    } else {
        Some(format!(
            "{} tied for 1st in Who Said It? with {top_score} pts ({players} players, {rounds} rounds)",
            winners.join(" & "),
        ))
    }
}

/// Milliseconds elapsed since `round` was posted, or `0` if a click arrived before
/// `asked_at` moved on from an earlier round (so rounds 2+ never lose their speed bonus).
fn elapsed_for_round(asked_at: &(usize, Instant), round: usize) -> u64 {
    if asked_at.0 == round {
        asked_at.1.elapsed().as_millis() as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_for_round_ignores_stale_timestamp_from_previous_round() {
        let old = Instant::now() - Duration::from_secs(25);
        assert_eq!(elapsed_for_round(&(0, old), 1), 0);

        let recent = Instant::now() - Duration::from_millis(500);
        let took = elapsed_for_round(&(1, recent), 1);
        assert!((450..5_000).contains(&took), "unexpected elapsed: {took}");
    }
}
