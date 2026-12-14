//! The buttons, menus and bet modal. Each handler checks and changes the game in one
//! database transaction, and only talks to Discord after it committed.
//!
//! Redrawing a status message after a change reads the season again, draws it and edits the
//! message while holding that message's redraw lock ([`redraw_lock`]). When two people bet at
//! once, the second redraw waits for the first and then shows both bets; without the lock,
//! the slower drawing could land last and show the older state.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use anyhow::{Context as _, bail};
use chrono::Utc;
use rusqlite::Connection;
use tracing::{info, warn};
use twilight_model::channel::message::component::Component;

use super::ledger::{self, CLAIM, Season, TAX_THRESHOLD, check_bet, ledger};
use super::ui::{self, Action, PickKind, View};
use super::{graph, names, render, store};
use crate::core::errors::UserError;
use crate::core::{
    BotCtx, BotEvent, ComponentInteraction, ModalInteraction, Respond as _, Response, Result,
    user_error,
};
use crate::util::discord::{ChannelId, Draft, GuildId, MessageId, UserId, no_pings};

const SERVER_ONLY: &str = "The wheel only works in a server.";
const NO_GAME: &str = "There's no game running. Start one with /wheel status.";
const NOT_CURRENT: &str = "This message shows an older round. Tap below to update it.";
const SEASON_CHANGED: &str =
    "The season changed since this confirmation was made. Run /wheel reset again.";

/// A season as loaded, and whether it's the one being played.
pub struct Game {
    pub season: Season,
    pub active: bool,
}

impl Game {
    fn latest(&self) -> usize {
        self.season.rounds.len() - 1
    }
}

/// A status message: the round as a picture, with its buttons under it.
pub struct Status {
    /// The picture's file name and PNG.
    pub picture: (String, Vec<u8>),
    pub buttons: Vec<Component>,
}

impl Status {
    /// Replaces the message this status's button was on, after [`ComponentInteraction::defer`].
    /// Clears the embed that status messages from before the picture had.
    fn update(self) -> Draft {
        let (name, png) = self.picture;
        Draft::new()
            .embeds(Vec::new())
            .remove_all_files()
            .file(name, png)
            .components(self.buttons)
    }
}

/// The picture and buttons of round `index` of a game.
pub async fn status_message(
    ctx: &BotCtx,
    guild: GuildId,
    game: &Game,
    index: usize,
) -> Result<Status> {
    let names = names::lookup(ctx, guild, &ledger::users(&game.season)).await;
    let (season, active) = (game.season.clone(), game.active);
    // Drawing takes some CPU and can read font files, so it runs on tokio's blocking threads.
    let (png, buttons) = tokio::task::spawn_blocking(move || {
        let numbers = ledger(&season);
        let view = View {
            season: &season,
            ledger: &numbers,
            index,
            active,
            names: &names,
        };
        let png = render::round_png(&view)?;
        anyhow::Ok((png, ui::status_buttons(&view)))
    })
    .await??;

    // Discord blurs files named SPOILER_, which hides the winner as voltgpt did.
    let round = &game.season.rounds[index];
    let file = match round.winner {
        Some(_) => format!("SPOILER_round-{}.png", round.number),
        None => format!("round-{}.png", round.number),
    };
    Ok(Status {
        picture: (file, png),
        buttons,
    })
}

/// Posts round `index` as a new message in `channel` and remembers it as the server's
/// status message. `content` is the line above the picture.
pub async fn post_status(
    ctx: &BotCtx,
    channel: ChannelId,
    guild: GuildId,
    game: &Game,
    index: usize,
    content: &str,
) -> Result<()> {
    let status = status_message(ctx, guild, game, index).await?;
    let (name, png) = status.picture;
    let message = Draft::new()
        .content(content)
        .file(name, png)
        .components(status.buttons)
        .allowed_mentions(no_pings());
    let sent = message.send(&ctx.http, channel).await?;
    remember_status(ctx, guild, channel, sent.id).await;
    Ok(())
}

/// Renders the season's balance history chart as a PNG.
pub async fn history_png(ctx: &BotCtx, guild: GuildId, season: &Season) -> Result<Vec<u8>> {
    let names = names::lookup(ctx, guild, &ledger::players(season)).await;
    let season = season.clone();
    tokio::task::spawn_blocking(move || graph::history_png(&season, &names)).await?
}

/// Posts the season's final balance history chart in `channel`.
async fn post_history(
    ctx: &BotCtx,
    channel: ChannelId,
    guild: GuildId,
    season: &Season,
) -> Result<()> {
    let history = ledger::balance_history(season);
    if history.rounds.is_empty() || history.players.is_empty() {
        return Ok(());
    }
    let png = history_png(ctx, guild, season).await?;
    let content = format!(
        "Season {} is complete! Here's how everyone's balance changed over the season.",
        season.number
    );
    Draft::new()
        .content(content)
        .file("wheel-history.png", png)
        .allowed_mentions(no_pings())
        .send(&ctx.http, channel)
        .await?;
    Ok(())
}

/// Saves which message shows the wheel in this server (see [`redraw_last`]).
pub async fn remember_status(ctx: &BotCtx, guild: GuildId, channel: ChannelId, message: MessageId) {
    let (g, c, m) = (guild.get(), channel.get(), message.get());
    if let Err(err) = ctx
        .db
        .call(move |conn| Ok(store::set_status_message(conn, g, c, m)?))
        .await
    {
        warn!("couldn't remember the wheel status message: {err:#}");
    }
}

/// Redraws the server's newest status message after an admin command changed the wheel.
/// `Some(true)` when it was updated, `Some(false)` when the message is gone, `None` when
/// none was ever posted.
pub async fn redraw_last(ctx: &BotCtx, guild: GuildId) -> Option<bool> {
    let g = guild.get();
    let (channel, message) = ctx
        .db
        .call(move |conn| Ok(store::status_message(conn, g)?))
        .await
        .ok()
        .flatten()?;
    let game = ctx.db.call(move |conn| active_game(conn, g)).await.ok()?;
    let index = game.latest();
    let channel = ChannelId::new(channel);
    Some(edit_status(ctx, channel, MessageId::new(message), guild, &game, index).await)
}

/// One lock per status message, held while the message is read, drawn and edited, plus how
/// many redraws are waiting for each round ID on that message.
#[derive(Default)]
struct Redraw {
    lock: tokio::sync::Mutex<()>,
    waiting: Mutex<HashMap<i64, usize>>,
}

impl Redraw {
    /// Notes that a redraw for `round` is waiting for this message's lock.
    fn queue(&self, round: i64) {
        *self.waiting.lock().unwrap().entry(round).or_default() += 1;
    }

    /// Takes this redraw's turn for `round`. Returns `true` when another redraw for the
    /// same message and round is already waiting behind it, so this one can be skipped.
    fn superseded(&self, round: i64) -> bool {
        let mut waiting = self.waiting.lock().unwrap();
        let left = waiting.get_mut(&round).map_or(0, |n| {
            *n = n.saturating_sub(1);
            *n
        });
        if left == 0 {
            waiting.remove(&round);
        }
        left > 0
    }
}

/// RAII guard for [`Redraw::queue`] so cancelling a task while awaiting the redraw lock
/// still releases its queued slot instead of permanently starving future redraws.
struct QueueGuard<'a> {
    redraw: &'a Redraw,
    round: i64,
    consumed: bool,
}

impl<'a> QueueGuard<'a> {
    fn new(redraw: &'a Redraw, round: i64) -> Self {
        redraw.queue(round);
        Self {
            redraw,
            round,
            consumed: false,
        }
    }

    fn take_turn(mut self) -> bool {
        self.consumed = true;
        self.redraw.superseded(self.round)
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if !self.consumed {
            let _ = self.redraw.superseded(self.round);
        }
    }
}

static REDRAWS: LazyLock<Mutex<HashMap<u64, Weak<Redraw>>>> = LazyLock::new(Mutex::default);

/// The message's redraw lock (made while a redraw is running, and pruned once idle).
fn redraw_lock(message: MessageId) -> Arc<Redraw> {
    redraw_lock_in(&REDRAWS, message)
}

fn redraw_lock_in(map: &Mutex<HashMap<u64, Weak<Redraw>>>, message: MessageId) -> Arc<Redraw> {
    let mut locks = map.lock().unwrap();
    locks.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = locks.get(&message.get()).and_then(Weak::upgrade) {
        return existing;
    }
    let redraw = Arc::new(Redraw::default());
    locks.insert(message.get(), Arc::downgrade(&redraw));
    redraw
}

/// Round `index` of `game` as it is now: the season is read again, so a change someone else
/// saved after `game` was loaded shows too. Call it holding the [`redraw_lock`].
async fn fresh_status(ctx: &BotCtx, guild: GuildId, game: &Game, index: usize) -> Result<Status> {
    let (season, round) = (game.season.id, game.season.rounds[index].id);
    let game = ctx
        .db
        .call(move |conn| {
            Ok(Game {
                season: store::load_season(conn, season)?,
                active: store::active_season(conn, guild.get())? == Some(season),
            })
        })
        .await?;
    // An undone winner removes the round after it: then the latest round is shown.
    let index = game
        .season
        .rounds
        .iter()
        .position(|r| r.id == round)
        .unwrap_or(game.latest());
    status_message(ctx, guild, &game, index).await
}

/// Shows round `index` on the status message the button was on, after
/// [`ComponentInteraction::defer`].
async fn update_status(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    game: &Game,
    index: usize,
) -> Result<()> {
    let redraw = redraw_lock(i.message.id);
    let _turn = redraw.lock.lock().await;
    let status = fresh_status(ctx, guild, game, index).await?;
    i.edit_response(ctx, status.update()).await?;
    Ok(())
}

/// Loads the server's game. Fails with [`NO_GAME`] if there is none.
pub fn active_game(conn: &Connection, guild: u64) -> Result<Game> {
    let id = store::active_season(conn, guild)?.ok_or_else(|| user_error(NO_GAME))?;
    Ok(Game {
        season: store::load_season(conn, id)?,
        active: true,
    })
}

/// Loads the server's game and checks that `round` is its open, latest round.
fn open_round(conn: &Connection, guild: u64, round: i64) -> Result<Game> {
    let game = active_game(conn, guild)?;
    match game.season.rounds.last() {
        Some(last) if last.id == round && last.winner.is_none() => Ok(game),
        _ => Err(user_error(NOT_CURRENT)),
    }
}

fn now() -> i64 {
    Utc::now().timestamp()
}

fn require_admin(ctx: &BotCtx, user: UserId, what: &str) -> Result<()> {
    if ctx.is_admin(user) {
        Ok(())
    } else {
        Err(user_error(format!("Only admins can {what}.")))
    }
}

pub async fn on_component(ctx: &BotCtx, i: &ComponentInteraction, action: &str) -> Result<()> {
    let guild = i.guild_id.ok_or_else(|| user_error(SERVER_ONLY))?;
    let parsed = Action::parse(action);
    // The status message a press is about: the message of a status button, or the one a
    // private menu or bet slip remembers. Used for the button under the stale-round error.
    let status = match &parsed {
        Some(
            Action::Claim { .. }
            | Action::Bet { .. }
            | Action::Unbet { .. }
            | Action::Winner { .. },
        ) => Some(i.message.id.get()),
        Some(
            Action::Pick { message, .. }
            | Action::Stake { message, .. }
            | Action::Other { message, .. },
        ) => Some(*message),
        _ => None,
    };
    let result = handle_component(ctx, i, guild, parsed, action).await;
    match result {
        // The round on that message is over: say so, with a button to the current one.
        Err(err) => {
            if let Some(response) = not_current_response(&err, status) {
                i.create_response(ctx, Response::Message(response)).await?;
                Ok(())
            } else {
                Err(err)
            }
        }
        Ok(()) => Ok(()),
    }
}

/// Whether `err` is the [`NOT_CURRENT`] error.
fn is_not_current(err: &anyhow::Error) -> bool {
    err.downcast_ref::<UserError>()
        .is_some_and(|e| e.0 == NOT_CURRENT)
}

/// Builds the ephemeral stale-round reply with its "View Current Round" button when `err`
/// is [`NOT_CURRENT`] and we know which status message the interaction came from.
fn not_current_response(err: &anyhow::Error, status_message: Option<u64>) -> Option<Draft> {
    let message = status_message?;
    if !is_not_current(err) {
        return None;
    }
    let (text, button) = ui::not_current(NOT_CURRENT, message);
    Some(Draft::new().content(text).components(button).ephemeral())
}

/// The status message a modal is about, for the button under a stale-round error.
fn modal_status_message(parsed: Option<&Action>) -> Option<u64> {
    match parsed {
        Some(Action::Amount { message, .. }) => Some(*message),
        _ => None,
    }
}

async fn handle_component(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    parsed: Option<Action>,
    action: &str,
) -> Result<()> {
    match parsed {
        Some(Action::Current) => current(ctx, i, guild).await,
        Some(Action::Refresh { message }) => refresh(ctx, i, guild, MessageId::new(message)).await,
        Some(Action::Claim { round }) => claim(ctx, i, guild, round).await,
        Some(Action::Bet { round }) => open_menu(ctx, i, guild, PickKind::Place, round).await,
        Some(Action::Unbet { round }) => open_menu(ctx, i, guild, PickKind::Remove, round).await,
        Some(Action::Winner { round }) => open_menu(ctx, i, guild, PickKind::Winner, round).await,
        Some(Action::Undo { round }) => undo(ctx, i, guild, round).await,
        Some(Action::Pick {
            kind,
            round,
            message,
            ..
        }) => picked(ctx, i, guild, kind, round, MessageId::new(message)).await,
        Some(Action::Reset {
            keep_options,
            season,
        }) => confirm_reset(ctx, i, guild, keep_options, season).await,
        Some(Action::Help { season }) => help(ctx, i, guild, season).await,
        Some(Action::Rename { round }) => rename(ctx, i, guild, round).await,
        Some(Action::Stake {
            round,
            on,
            message,
            percent,
        }) => stake(ctx, i, guild, round, on, message, percent).await,
        Some(Action::Other { round, on, message }) => {
            other_amount(ctx, i, guild, round, on, message).await
        }
        // A confirmation from before the confirm modal: it doesn't say which season it ends.
        None if action.starts_with("reset:") => Err(user_error(SEASON_CHANGED)),
        Some(Action::Amount { .. } | Action::Name { .. } | Action::NewSeason { .. }) | None => {
            bail!("unknown action {action:?}")
        }
    }
}

pub async fn on_modal(ctx: &BotCtx, i: &ModalInteraction, action: &str) -> Result<()> {
    let guild = i.guild_id.ok_or_else(|| user_error(SERVER_ONLY))?;
    let parsed = Action::parse(action);
    let status = modal_status_message(parsed.as_ref());
    let result = match parsed {
        Some(Action::Amount { round, on, message }) => {
            amount_entered(ctx, i, guild, round, on, message).await
        }
        Some(Action::Name { round }) => name_entered(ctx, i, guild, round).await,
        Some(Action::NewSeason {
            keep_options,
            season,
        }) => reset(ctx, i, guild, keep_options, season).await,
        _ => bail!("unknown modal {action:?}"),
    };
    match result {
        // The round on that message is over: say so, with a button to the current one.
        Err(err) => {
            if let Some(response) = not_current_response(&err, status) {
                i.create_response(ctx, Response::Message(response)).await?;
                Ok(())
            } else {
                Err(err)
            }
        }
        Ok(()) => Ok(()),
    }
}

/// The amount modal of a bet slip was sent.
async fn amount_entered(
    ctx: &BotCtx,
    i: &ModalInteraction,
    guild: GuildId,
    round: i64,
    on: u64,
    message: u64,
) -> Result<()> {
    let input = modal_value(i).unwrap_or_default();
    let (game, amount) = place_bet(ctx, guild, round, i.user.id.get(), on, input).await?;
    // The modal came from a bet slip, which is updated in place.
    i.defer(ctx).await?;
    let note = format!("✅ Bet {amount}.");
    let slip = slip(ctx, guild, &game, i.user.id.get(), on, message, Some(&note)).await?;
    i.edit_response(ctx, slip).await?;
    edit_status(
        ctx,
        i.channel_id,
        MessageId::new(message),
        guild,
        &game,
        game.latest(),
    )
    .await;
    Ok(())
}

/// A bet slip button: bets a share of the player's money.
async fn stake(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round: i64,
    on: u64,
    message: u64,
    percent: i64,
) -> Result<()> {
    let input = format!("{percent}%");
    let (game, amount) = place_bet(ctx, guild, round, i.user.id.get(), on, input).await?;
    i.defer(ctx).await?;
    let note = format!("✅ Bet {amount}.");
    let slip = slip(ctx, guild, &game, i.user.id.get(), on, message, Some(&note)).await?;
    i.edit_response(ctx, slip).await?;
    edit_status(
        ctx,
        i.channel_id,
        MessageId::new(message),
        guild,
        &game,
        game.latest(),
    )
    .await;
    Ok(())
}

/// The bet slip's "Other amount…": the modal to type an amount.
async fn other_amount(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round: i64,
    on: u64,
    message: u64,
) -> Result<()> {
    // The modal must be the first response, so no deferring: the name is usually cached.
    let game = ctx
        .db
        .call(move |conn| open_round(conn, guild.get(), round))
        .await?;
    let user = i.user.id.get();
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;
    let existing = game.season.rounds[game.latest()]
        .bets
        .iter()
        .find(|b| b.by == user && b.on == on)
        .map_or(0, |b| b.amount);
    let names = names::lookup(ctx, guild, &[on]).await;
    let modal = ui::amount_modal(
        round,
        on,
        message,
        ui::name(&names, on),
        current.money(user),
        current.usable(user) + existing,
        existing,
    );
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

/// Checks and saves a bet in one transaction. Returns the game after it and the amount.
async fn place_bet(
    ctx: &BotCtx,
    guild: GuildId,
    round: i64,
    by: u64,
    on: u64,
    input: String,
) -> Result<(Game, i64)> {
    let (game, amount) = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let game = open_round(&tx, guild.get(), round)?;
            let amount = check_bet(&game.season, by, on, &input).map_err(user_error)?;
            store::place_bet(&tx, round, &ledger::Bet { by, on, amount })?;
            let season = store::load_season(&tx, game.season.id)?;
            tx.commit()?;
            Ok((
                Game {
                    season,
                    active: true,
                },
                amount,
            ))
        })
        .await?;
    info!("bet {amount} on {on}");
    Ok((game, amount))
}

/// The bet slip of `user` for option `on`, as an edit of the private message it's on.
async fn slip(
    ctx: &BotCtx,
    guild: GuildId,
    game: &Game,
    user: u64,
    on: u64,
    message: u64,
    note: Option<&str>,
) -> Result<Draft> {
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;
    let names = names::lookup(ctx, guild, &[on]).await;
    let (content, buttons) = ui::bet_slip(
        &game.season,
        current,
        user,
        on,
        ui::name(&names, on),
        message,
        note,
    );
    Ok(Draft::new().content(content).components(buttons))
}

/// "View Current Round": shows the latest round on this message.
async fn current(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId) -> Result<()> {
    let game = ctx
        .db
        .call(move |conn| active_game(conn, guild.get()))
        .await?;
    // Looking up names and drawing can take longer than Discord waits for an answer.
    i.defer(ctx).await?;
    update_status(ctx, i, guild, &game, game.latest()).await?;
    Ok(())
}

/// "View Current Round" under the stale-round error: shows the current round on the status
/// message the error was about, and replaces the error with a short note.
async fn refresh(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    message: MessageId,
) -> Result<()> {
    let game = ctx
        .db
        .call(move |conn| active_game(conn, guild.get()))
        .await?;
    // Looking up names and drawing can take longer than Discord waits for an answer.
    i.defer(ctx).await?;
    let index = game.latest();
    let number = game.season.rounds[index].number;
    let text = if edit_status(ctx, i.channel_id, message, guild, &game, index).await {
        format!("The wheel message now shows round {number}.")
    } else {
        "That wheel message is gone. Run /wheel status for the current round.".to_string()
    };
    let note = Draft::new().content(text).components(Vec::new());
    i.edit_response(ctx, note).await?;
    Ok(())
}

async fn claim(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, round: i64) -> Result<()> {
    let user = i.user.id.get();
    let (game, claimed) = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let game = open_round(&tx, guild.get(), round)?;
            let claimed = store::claim(&tx, round, user)?;
            let season = store::load_season(&tx, game.season.id)?;
            tx.commit()?;
            Ok((
                Game {
                    season,
                    active: true,
                },
                claimed,
            ))
        })
        .await?;
    if !claimed {
        return Err(user_error("You've already claimed this round!"));
    }
    info!("claimed");

    // Looking up names and drawing can take longer than Discord waits for an answer.
    i.defer(ctx).await?;
    update_status(ctx, i, guild, &game, game.latest()).await?;
    let followup = Draft::new().content(claimed_text(&game, user)).ephemeral();
    i.create_followup(ctx, followup).await?;
    Ok(())
}

/// Place Bet, Remove Bet and Set Winner: a private menu to pick a user.
async fn open_menu(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    kind: PickKind,
    round: i64,
) -> Result<()> {
    if kind == PickKind::Winner {
        require_admin(ctx, i.user.id, "pick winners")?;
    }
    let game = ctx
        .db
        .call(move |conn| open_round(conn, guild.get(), round))
        .await?;
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;
    let user = i.user.id.get();

    let choices: Vec<u64> = match kind {
        PickKind::Place => {
            if current.money(user) <= 0 {
                return Err(user_error(format!(
                    "You have nothing to bet yet. Press Claim for {CLAIM}."
                )));
            }
            current.options_left.clone()
        }
        PickKind::Remove => game.season.rounds[game.latest()]
            .bets
            .iter()
            .filter(|b| b.by == user)
            .map(|b| b.on)
            .collect(),
        PickKind::Winner => current.options_left.clone(),
    };
    if choices.is_empty() {
        return Err(user_error(match kind {
            PickKind::Remove => "You don't have any bets in this round.",
            _ => "Nobody is on the wheel yet. Admins add options with /wheel add.",
        }));
    }

    i.defer_ephemeral(ctx).await?;
    let names = names::lookup(ctx, guild, &choices).await;
    // Under each name: the movie, or for Remove bet how much is on it.
    let descriptions: HashMap<u64, String> = match kind {
        PickKind::Remove => game.season.rounds[game.latest()]
            .bets
            .iter()
            .filter(|b| b.by == user)
            .map(|b| (b.on, format!("Your bet: {}", b.amount)))
            .collect(),
        _ => game.season.movies.clone(),
    };
    let (content, menu) = ui::pick_menu(
        kind,
        round,
        i.message.id.get(),
        &choices,
        &names,
        &descriptions,
    );
    let menu = Draft::new().content(content).components(menu);
    i.edit_response(ctx, menu).await?;
    Ok(())
}

/// A user was picked in one of the menus.
async fn picked(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    kind: PickKind,
    round: i64,
    message: MessageId,
) -> Result<()> {
    let on: u64 = i.values.first().context("nothing selected")?.parse()?;
    if on == 0 {
        bail!("invalid user id 0 in wheel pick menu");
    }
    let user = i.user.id.get();
    match kind {
        PickKind::Place => {
            let game = ctx
                .db
                .call(move |conn| open_round(conn, guild.get(), round))
                .await?;
            i.defer(ctx).await?;
            let slip = slip(ctx, guild, &game, user, on, message.get(), None).await?;
            i.edit_response(ctx, slip).await?;
        }
        PickKind::Remove => {
            let game = ctx
                .db
                .call(move |conn| {
                    let tx = conn.transaction()?;
                    let game = open_round(&tx, guild.get(), round)?;
                    if !store::remove_bet(&tx, round, user, on)? {
                        return Err(user_error("That bet is already gone."));
                    }
                    let season = store::load_season(&tx, game.season.id)?;
                    tx.commit()?;
                    Ok(Game {
                        season,
                        active: true,
                    })
                })
                .await?;
            info!("removed the bet on {on}");
            let names = names::lookup(ctx, guild, &[on]).await;
            let text = format!("Removed your bet on {}.", ui::name(&names, on));
            i.create_response(ctx, update_text(text)).await?;
            edit_status(ctx, i.channel_id, message, guild, &game, game.latest()).await;
        }
        PickKind::Winner => {
            require_admin(ctx, i.user.id, "pick winners")?;
            let game = ctx
                .db
                .call(move |conn| {
                    let tx = conn.transaction()?;
                    let game = open_round(&tx, guild.get(), round)?;
                    let numbers = ledger(&game.season);
                    if !numbers.last().is_some_and(|n| n.options_left.contains(&on)) {
                        return Err(user_error("That option isn't on the wheel any more."));
                    }
                    store::set_winner(&tx, round, on, now())?;
                    let season = store::load_season(&tx, game.season.id)?;
                    tx.commit()?;
                    Ok(Game {
                        season,
                        active: true,
                    })
                })
                .await?;
            // Show the round that just ended, with the button to the new one.
            let resolved = game.latest() - 1;
            let number = game.season.rounds[resolved].number;
            info!("round {number} won by {on}");
            let names = names::lookup(ctx, guild, &[on]).await;
            let winner_name = ui::name(&names, on).to_string();
            let movie = game.season.movies.get(&on).cloned();
            ctx.publish(BotEvent::WheelRoundResolved {
                guild_id: guild,
                season: game.season.number,
                round: number,
                winner: UserId::new(on),
                winner_name: winner_name.clone(),
                movie: movie.clone(),
            });
            let winner = ui::with_movie(&winner_name, movie.as_deref());
            let text = format!("Set {winner} as the winner of round {number}.");
            i.create_response(ctx, update_text(text)).await?;
            edit_status(ctx, i.channel_id, message, guild, &game, resolved).await;
            if ledger::is_season_over(&game.season) {
                if let Err(err) = post_history(ctx, i.channel_id, guild, &game.season).await {
                    warn!("couldn't post the season balance history: {err:#}");
                }
            } else {
                // The channel only saw a blurred picture so far: open the new round under it,
                // with its buttons, so nobody has to press View Current Round first.
                let next = game.season.rounds[game.latest()].number;
                let line =
                    format!("Round {number} is over. Round {next} is open: claim and bet below.");
                if let Err(err) =
                    post_status(ctx, i.channel_id, guild, &game, game.latest(), &line).await
                {
                    warn!("couldn't post the new round: {err:#}");
                }
            }
        }
    }
    Ok(())
}

/// "Undo Winner" on a resolved round.
async fn undo(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, round: i64) -> Result<()> {
    require_admin(ctx, i.user.id, "undo a winner")?;
    let game = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let game = active_game(&tx, guild.get())?;
            let index = game
                .season
                .rounds
                .iter()
                .position(|r| r.id == round)
                .ok_or_else(|| user_error("This round is from a past season."))?;
            if !ledger::can_undo(&game.season, index) {
                return Err(user_error(
                    "Only the latest winner can be undone, and only while nobody has bet in the new round.",
                ));
            }
            store::undo_winner(&tx, round)?;
            let season = store::load_season(&tx, game.season.id)?;
            tx.commit()?;
            Ok(Game {
                season,
                active: true,
            })
        })
        .await?;
    info!(
        "undid the winner of round {}",
        game.season.rounds[game.latest()].number
    );
    // Looking up names and drawing can take longer than Discord waits for an answer.
    i.defer(ctx).await?;
    update_status(ctx, i, guild, &game, game.latest()).await?;
    Ok(())
}

/// "Help": the rules of the season this status message shows, privately.
async fn help(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, season: i64) -> Result<()> {
    let rules = ctx
        .db
        .call(move |conn| {
            if !store::seasons(conn, guild.get())?
                .iter()
                .any(|s| s.id == season)
            {
                return Err(user_error("That season isn't from this server."));
            }
            Ok(store::load_season(conn, season)?.rules)
        })
        .await?;
    let response = Draft::new().content(ui::help_text(rules)).ephemeral();
    i.create_response(ctx, Response::Message(response)).await?;
    Ok(())
}

/// "Change Name": the modal to type a name.
async fn rename(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, round: i64) -> Result<()> {
    let user = i.user.id.get();
    let current = ctx
        .db
        .call(move |conn| Ok(store::chosen_names(conn, guild.get())?.remove(&user)))
        .await?;
    let modal = ui::name_modal(round, current.as_deref());
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

/// The name modal was sent: saves the name and redraws the status message it came from.
async fn name_entered(
    ctx: &BotCtx,
    i: &ModalInteraction,
    guild: GuildId,
    round: i64,
) -> Result<()> {
    let input = modal_value(i).unwrap_or_default();
    let name = ui::clean_name(&input).map_err(user_error)?;
    let user = i.user.id.get();
    let saved = name.clone();
    let game = ctx
        .db
        .call(move |conn| {
            store::set_name(conn, guild.get(), user, saved.as_deref())?;
            Ok(active_game(conn, guild.get()).ok())
        })
        .await?;
    info!("changed a wheel name");

    let text = match &name {
        Some(name) => format!("The wheel now calls you **{name}**."),
        None => "The wheel shows your Discord name again.".to_string(),
    };
    let response = Draft::new().content(text).ephemeral();
    i.create_response(ctx, Response::Message(response)).await?;

    // Redraw the round the status message shows, if it's from the game being played.
    let index = game
        .as_ref()
        .and_then(|g| g.season.rounds.iter().position(|r| r.id == round));
    if let (Some(game), Some(index), Some(message)) = (game, index, &i.message) {
        edit_status(ctx, i.channel_id, message.id, guild, &game, index).await;
    }
    Ok(())
}

/// The button of `/wheel reset`: opens the confirm modal, if the season it was made for is
/// still the one being played.
async fn confirm_reset(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    keep_options: bool,
    season: i64,
) -> Result<()> {
    require_admin(ctx, i.user.id, "start a new season")?;
    // Checked here too, so an old confirmation fails before anyone types in the modal.
    let active = ctx
        .db
        .call(move |conn| Ok(store::active_season(conn, guild.get())?))
        .await?;
    if active.unwrap_or(0) != season {
        return Err(user_error(SEASON_CHANGED));
    }
    let modal = ui::new_season_modal(keep_options, season);
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

/// The confirm modal of `/wheel reset`: ends season `season` (0: none) and starts the next.
async fn reset(
    ctx: &BotCtx,
    i: &ModalInteraction,
    guild: GuildId,
    keep_options: bool,
    season: i64,
) -> Result<()> {
    require_admin(ctx, i.user.id, "start a new season")?;
    if !ui::confirmed(&modal_value(i).unwrap_or_default()) {
        return Err(user_error(format!(
            "Type {} to start a new season.",
            ui::CONFIRM_WORD
        )));
    }
    let number = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            // Checked in the same transaction that starts the season, so of two submits of
            // the same confirmation only the first starts one.
            let active = store::active_season(&tx, guild.get())?;
            if active.unwrap_or(0) != season {
                return Err(user_error(SEASON_CHANGED));
            }
            let mut options = Vec::new();
            let mut movies = Vec::new();
            if let Some(old) = active {
                if keep_options {
                    let old = store::load_season(&tx, old)?;
                    // Movies that won were watched, so only the others come along.
                    let won: Vec<u64> = old.rounds.iter().filter_map(|r| r.winner).collect();
                    movies = old
                        .movies
                        .into_iter()
                        .filter(|(user, _)| !won.contains(user))
                        .collect();
                    options = old.options;
                }
                store::end_season(&tx, old, now())?;
            }
            let new = store::start_season(&tx, guild.get(), &options, now())?;
            for (user, movie) in movies {
                store::set_movie(&tx, new, user, Some(&movie))?;
            }
            // Clear the previous season's remembered status message so new-season edits
            // don't overwrite the old season's final card.
            tx.execute(
                "DELETE FROM wheel_status_messages WHERE guild_id = ?1",
                [guild.get()],
            )?;
            let number = store::seasons(&tx, guild.get())?.len();
            tx.commit()?;
            Ok(number)
        })
        .await?;
    info!("started season {number}");
    let text = format!("Started season {number}. Show it with /wheel status.");
    // Replaces the confirmation the modal came from, so its button is gone.
    i.create_response(ctx, update_text(text)).await?;
    Ok(())
}

/// The private note after Claim: what the player has now and the bet that avoids the tax.
fn claimed_text(game: &Game, user: u64) -> String {
    let numbers = ledger(&game.season);
    match numbers.last().and_then(|n| n.standing(user)) {
        Some(s) => format!(
            "Claimed {CLAIM}! You have {} this round. Bet at least {} ({TAX_THRESHOLD}%) to avoid the tax.",
            s.money,
            s.safe_bet()
        ),
        None => format!("Claimed {CLAIM}!"),
    }
}

/// Replaces a private menu with a line of text.
fn update_text(text: String) -> Response {
    Response::UpdateMessage(Draft::new().content(text).components(Vec::new()))
}

/// Shows round `index` on the public status message after a change made from a private
/// menu. Failing isn't an error, for example when the message was deleted: the change is
/// saved either way.
async fn edit_status(
    ctx: &BotCtx,
    channel: ChannelId,
    message: MessageId,
    guild: GuildId,
    game: &Game,
    index: usize,
) -> bool {
    let round = game.season.rounds[index].id;
    let redraw = redraw_lock(message);
    let queued = QueueGuard::new(&redraw, round);
    let _turn = redraw.lock.lock().await;
    // Ten people claiming at once would mean ten pictures in a row. When another redraw
    // for the same message and round is queued behind this one, it reads the season fresh
    // and shows this change too: let it draw.
    if queued.take_turn() {
        return true;
    }
    let edit = match fresh_status(ctx, guild, game, index).await {
        Ok(status) => status.update(),
        Err(err) => {
            warn!("couldn't draw the wheel status: {err:#}");
            return false;
        }
    };
    match edit.edit(&ctx.http, channel, message).await {
        Ok(_) => true,
        Err(err) => {
            warn!("couldn't update the wheel status message: {err}");
            false
        }
    }
}

/// The text typed into a modal (each wheel modal has one field).
fn modal_value(i: &ModalInteraction) -> Option<String> {
    i.first_value().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_model::channel::message::MessageFlags;

    #[test]
    fn redraw_lock_keys_per_message_and_prunes_stale_entries() {
        let map: Mutex<HashMap<u64, Weak<Redraw>>> = Mutex::default();
        let m1 = MessageId::new(101);
        let m2 = MessageId::new(202);

        let lock1a = redraw_lock_in(&map, m1);
        let lock1b = redraw_lock_in(&map, m1);
        let lock2 = redraw_lock_in(&map, m2);
        assert!(Arc::ptr_eq(&lock1a, &lock1b));
        assert!(!Arc::ptr_eq(&lock1a, &lock2));
        assert_eq!(map.lock().unwrap().len(), 2);

        // Once both references to m1 are dropped, the next lookup prunes m1's dead Weak.
        drop(lock1a);
        drop(lock1b);
        let _lock3 = redraw_lock_in(&map, MessageId::new(303));
        let guard = map.lock().unwrap();
        assert!(!guard.contains_key(&m1.get()));
        assert!(guard.contains_key(&m2.get()));
        assert!(guard.contains_key(&303));
    }

    #[test]
    fn redraw_coalesces_same_round_but_not_different_rounds() {
        let redraw = Redraw::default();

        // Two queued redraws for round 10: the first is superseded, the second draws.
        redraw.queue(10);
        redraw.queue(10);
        assert!(redraw.superseded(10));
        assert!(!redraw.superseded(10));

        // Overlapping redraws for different rounds on the same message never drop each other.
        redraw.queue(10);
        redraw.queue(11);
        assert!(!redraw.superseded(10));
        assert!(!redraw.superseded(11));
        assert!(redraw.waiting.lock().unwrap().is_empty());

        // Dropping a QueueGuard without taking a turn (e.g., cancelled task) cleans up its slot.
        let cancelled = QueueGuard::new(&redraw, 42);
        let active = QueueGuard::new(&redraw, 42);
        drop(cancelled);
        assert!(!active.take_turn());
        assert!(redraw.waiting.lock().unwrap().is_empty());
    }

    #[test]
    fn not_current_response_attaches_refresh_button_for_stale_modal() {
        let parsed = Action::parse("amount:7:2:999");
        let status = modal_status_message(parsed.as_ref());
        assert_eq!(status, Some(999));
        assert_eq!(modal_status_message(Action::parse("name:7").as_ref()), None);
        assert_eq!(
            modal_status_message(Action::parse("newseason:0:1").as_ref()),
            None
        );

        let err = user_error(NOT_CURRENT);
        let draft = not_current_response(&err, status).expect("should build refresh reply");
        assert_eq!(draft.content.as_deref(), Some(NOT_CURRENT));
        assert_eq!(draft.flags, Some(MessageFlags::EPHEMERAL));
        let rows = serde_json::to_value(draft.components.unwrap()).unwrap();
        let button = &rows[0]["components"][0];
        assert_eq!(button["custom_id"], "wheel:refresh:999");
        assert_eq!(button["label"], "View Current Round");

        // Unrelated errors or missing status messages pass through untouched.
        assert!(not_current_response(&user_error("other"), status).is_none());
        assert!(not_current_response(&err, None).is_none());
    }
}
