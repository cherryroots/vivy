//! The buttons, menus and bet modal. Each handler checks and changes the game in one
//! database transaction, and only talks to Discord after it committed.
//!
//! Redrawing a status message after a change reads the season again, draws it and edits the
//! message while holding that message's redraw lock ([`redraw_lock`]). When two people bet at
//! once, the second redraw waits for the first and then shows both bets; without the lock,
//! the slower drawing could land last and show the older state.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use anyhow::{Context as _, bail};
use chrono::Utc;
use rusqlite::Connection;
use tracing::{info, warn};
use twilight_model::channel::message::component::Component;

use super::ledger::{
    self, CLAIM, Rules, STARTING_BALANCE, Season, TAX_THRESHOLD, check_bet, ledger,
};
use super::ui::{self, Action, PickKind, View};
use super::{admin, graph, names, render, store};
use crate::core::errors::UserError;
use crate::core::{
    BotCtx, BotEvent, ComponentInteraction, ModalInteraction, Respond as _, Response, Result,
    user_error,
};
use crate::util::count;
use crate::util::discord::{ChannelId, Draft, GuildId, MessageId, UserId, no_pings};

const MAX_NEXT_ROUND_MESSAGES: usize = 128;

#[derive(Default)]
struct NextRoundMessages {
    entries: HashMap<i64, (ChannelId, MessageId)>,
    order: VecDeque<i64>,
}

impl NextRoundMessages {
    fn insert(&mut self, round: i64, msg: (ChannelId, MessageId)) {
        if self.entries.insert(round, msg).is_some() {
            self.order.retain(|&id| id != round);
        }
        self.order.push_back(round);
        while self.entries.len() > MAX_NEXT_ROUND_MESSAGES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, round: i64) -> Option<(ChannelId, MessageId)> {
        let removed = self.entries.remove(&round);
        if removed.is_some() {
            self.order.retain(|&id| id != round);
        }
        removed
    }
}

/// Tracks the newly posted Round N+1 message for each recently resolved round ID so
/// `Undo Winner` can cleanly delete or void it instead of leaving an orphan open card.
static NEXT_ROUND_MESSAGES: LazyLock<Mutex<NextRoundMessages>> = LazyLock::new(Mutex::default);

const SERVER_ONLY: &str = "The wheel only works in a server.";
const NO_GAME: &str = "There's no game running. Start one with /wheel status.";
const NOT_CURRENT: &str = "This message shows an older round. Tap below to update it.";
const SEASON_CHANGED: &str =
    "The season changed since this confirmation was made. Open /wheel admin to start a new season.";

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

/// Posts round `index` as a new message in `channel`, remembers it as the server's
/// status message, and returns its Discord message ID. `content` is the line above the picture.
async fn post_status(
    ctx: &BotCtx,
    channel: ChannelId,
    guild: GuildId,
    game: &Game,
    index: usize,
    content: &str,
) -> Result<MessageId> {
    let status = status_message(ctx, guild, game, index).await?;
    let (name, png) = status.picture;
    let message = Draft::new()
        .content(content)
        .file(name, png)
        .components(status.buttons)
        .allowed_mentions(no_pings());
    let sent = message.send(&ctx.http, channel).await?;
    remember_status(ctx, guild, channel, sent.id).await;
    Ok(sent.id)
}

/// Renders the season's balance history chart as a PNG.
pub async fn history_png(ctx: &BotCtx, guild: GuildId, season: &Season) -> Result<Vec<u8>> {
    let names = names::lookup(ctx, guild, &ledger::players(season)).await;
    let season = season.clone();
    tokio::task::spawn_blocking(move || graph::history_png(&season, &names)).await?
}

/// Posts the season's final balance history chart in `channel`. Returns the sent message ID
/// when a chart was posted.
async fn post_history(
    ctx: &BotCtx,
    channel: ChannelId,
    guild: GuildId,
    season: &Season,
    teaser: Option<&str>,
) -> Result<Option<MessageId>> {
    let history = ledger::balance_history(season);
    if history.rounds.is_empty() || history.players.is_empty() {
        return Ok(None);
    }
    let png = history_png(ctx, guild, season).await?;
    let won: Vec<u64> = season.rounds.iter().filter_map(|r| r.winner).collect();
    let remaining = season.options.iter().filter(|o| !won.contains(o)).count();
    let complete = if remaining == 1 {
        format!(
            "Season {} betting is complete (only 1 option remains on the wheel)! Here's how everyone's balance changed over the season.",
            season.number
        )
    } else {
        format!(
            "Season {} is complete! Here's how everyone's balance changed over the season.",
            season.number
        )
    };
    let content = match teaser {
        Some(t) => format!("{t}\n{complete}"),
        None => complete,
    };
    let sent = Draft::new()
        .content(content)
        .file("SPOILER_wheel-history.png", png)
        .allowed_mentions(no_pings())
        .send(&ctx.http, channel)
        .await?;
    Ok(Some(sent.id))
}

/// Posts the final balance history chart for a completed season (used by `admin.rs` when
/// picking the final winner from the admin panel) and tracks it so Undo Winner can clean it up.
pub(super) async fn post_season_complete_history(
    ctx: &BotCtx,
    fallback_channel: ChannelId,
    guild: GuildId,
    season: &Season,
    resolved_index: usize,
    round_id: i64,
) {
    let g = guild.get();
    let channel = ctx
        .db
        .read(move |conn| Ok(store::status_message(conn, g)?))
        .await
        .ok()
        .flatten()
        .map(|(ch, _)| ChannelId::new(ch))
        .unwrap_or(fallback_channel);
    let teaser = winner_teaser(season, resolved_index);
    match post_history(ctx, channel, guild, season, Some(&teaser)).await {
        Ok(Some(msg_id)) => {
            NEXT_ROUND_MESSAGES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(round_id, (channel, msg_id));
        }
        Ok(None) => {}
        Err(err) => warn!("couldn't post the season balance history: {err:#}"),
    }
}

/// Deletes (or voids) any follow-up message posted when `round` was resolved (next round card
/// or final balance history chart).
pub(super) async fn cleanup_resolved_followup(
    ctx: &BotCtx,
    round: i64,
    round_num: i64,
    fallback: Option<(ChannelId, MessageId)>,
) {
    let orphan = NEXT_ROUND_MESSAGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(round)
        .or(fallback);
    if let Some((orphan_ch, orphan_msg)) = orphan
        && let Err(del_err) = ctx.http.delete_message(orphan_ch, orphan_msg).await
    {
        warn!("couldn't delete orphaned round message {orphan_msg}: {del_err}; voiding instead");
        let voided = Draft::new()
            .content(format!(
                "*(This message was voided because Round {round_num}'s winner was undone.)*"
            ))
            .components(Vec::new())
            .remove_all_files();
        let _ = voided.edit(&ctx.http, orphan_ch, orphan_msg).await;
    }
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
        .read(move |conn| Ok(store::status_message(conn, g)?))
        .await
        .ok()
        .flatten()?;
    let game = ctx.db.read(move |conn| active_game(conn, g)).await.ok()?;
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
        .read(move |conn| {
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
    if ctx.can_admin(user) {
        Ok(())
    } else {
        Err(user_error(format!("Only admins can {what}.")))
    }
}

pub async fn on_component(ctx: &BotCtx, i: &ComponentInteraction, action: &str) -> Result<()> {
    let guild = i.guild_id.ok_or_else(|| user_error(SERVER_ONLY))?;
    if let Some(adm) = action.strip_prefix("adm:") {
        return admin::on_component(ctx, i, guild, adm).await;
    }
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
            | Action::StakeExact { message, .. }
            | Action::Other { message, .. }
            | Action::BetFor { message, .. }
            | Action::RemoveSlip { message, .. }
            | Action::ConfirmWinner { message, .. },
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
        Some(Action::Bet { round }) => {
            open_menu(ctx, i, guild, PickKind::Place, round, i.message.id, false).await
        }
        Some(Action::BetFor { round, message }) => {
            open_menu(
                ctx,
                i,
                guild,
                PickKind::Place,
                round,
                MessageId::new(message),
                true,
            )
            .await
        }
        Some(Action::Unbet { round }) => {
            open_menu(ctx, i, guild, PickKind::Remove, round, i.message.id, false).await
        }
        Some(Action::RemoveSlip { round, on, message }) => {
            remove_from_slip(ctx, i, guild, round, on, MessageId::new(message)).await
        }
        Some(Action::Winner { round }) => {
            open_menu(ctx, i, guild, PickKind::Winner, round, i.message.id, false).await
        }
        Some(Action::ConfirmWinner { round, on, message }) => {
            commit_winner(ctx, i, guild, round, on, MessageId::new(message)).await
        }
        Some(Action::CancelConfirm) => {
            i.create_response(ctx, update_text("Cancelled.".to_string()))
                .await
        }
        Some(Action::Undo { round }) => undo(ctx, i, guild, round).await,
        Some(Action::Nav { season, index }) => navigate_round(ctx, i, guild, season, index).await,
        Some(Action::Graph { season }) => show_graph(ctx, i, guild, season).await,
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
        Some(Action::OpenAdmin) => admin::open_from_button(ctx, i, guild).await,
        Some(Action::Stake {
            round,
            on,
            message,
            percent,
        }) => stake(ctx, i, guild, round, on, message, format!("{percent}%")).await,
        Some(Action::StakeExact {
            round,
            on,
            message,
            amount,
        }) => stake(ctx, i, guild, round, on, message, amount.to_string()).await,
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
    if let Some(adm) = action.strip_prefix("adm:") {
        return admin::on_modal(ctx, i, guild, adm).await;
    }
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

/// A bet slip button: bets a percentage or exact amount of the player's money.
async fn stake(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round: i64,
    on: u64,
    message: u64,
    input: String,
) -> Result<()> {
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

/// Validates that `user` can open the "Other amount…" modal for option `on` on the latest
/// open round and returns `(money, max_for_option, existing_amount)`.
fn validate_other_amount(season: &Season, user: u64, on: u64) -> Result<(i64, i64, i64)> {
    if ledger::is_season_over(season) {
        return Err(user_error("This season is complete — betting is closed."));
    }
    let numbers = ledger(season);
    let current = numbers.last().context("a season has rounds")?;
    if current.options_left.len() <= 1 {
        return Err(user_error(
            "Need at least 2 options on the wheel before betting.",
        ));
    }
    if !current.options_left.contains(&on) {
        return Err(user_error("That option isn't on the wheel any more."));
    }
    let round = season.rounds.last().context("a season has rounds")?;
    let existing = round
        .bets
        .iter()
        .find(|b| b.by == user && b.on == on)
        .map_or(0, |b| b.amount);
    let bets = round.bets.iter().filter(|b| b.by == user).count();
    if existing == 0 && bets >= current.max_bets() {
        return Err(user_error(match season.rules {
            Rules::Pool => {
                "You can only bet on 1 option per round. Remove your other bet first to switch."
                    .to_string()
            }
            Rules::Classic => format!(
                "You can only bet on half of the options ({}).",
                current.max_bets()
            ),
        }));
    }
    Ok((
        current.money(user),
        current.usable(user).saturating_add(existing),
        existing,
    ))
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
        .read(move |conn| open_round(conn, guild.get(), round))
        .await?;
    let user = i.user.id.get();
    let (money, max, existing) = validate_other_amount(&game.season, user, on)?;
    let names = names::lookup(ctx, guild, &[on]).await;
    let modal = ui::amount_modal(
        round,
        on,
        message,
        ui::name(&names, on),
        money,
        max,
        existing,
    );
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

/// Transactional bet placement shared by stake buttons and the amount modal.
fn place_bet_in_tx(
    conn: &mut Connection,
    guild: u64,
    round: i64,
    by: u64,
    on: u64,
    input: &str,
) -> Result<(Game, i64)> {
    let tx = conn.transaction()?;
    let game = open_round(&tx, guild, round)?;
    let amount = check_bet(&game.season, by, on, input).map_err(user_error)?;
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
        .call(move |conn| place_bet_in_tx(conn, guild.get(), round, by, on, &input))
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
        .read(move |conn| active_game(conn, guild.get()))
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
        .read(move |conn| active_game(conn, guild.get()))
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

fn claim_in_tx(conn: &mut Connection, guild: u64, round: i64, user: u64) -> Result<(Game, bool)> {
    let tx = conn.transaction()?;
    let game = open_round(&tx, guild, round)?;
    if ledger::is_season_over(&game.season) {
        return Err(user_error("This season is complete — betting is closed."));
    }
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
}

async fn claim(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, round: i64) -> Result<()> {
    let user = i.user.id.get();
    let (game, claimed) = ctx
        .db
        .call(move |conn| claim_in_tx(conn, guild.get(), round, user))
        .await?;
    if !claimed {
        return Err(user_error("You've already claimed this round!"));
    }
    info!("claimed");

    // Looking up names and drawing can take longer than Discord waits for an answer.
    i.defer(ctx).await?;
    update_status(ctx, i, guild, &game, game.latest()).await?;
    let can_bet = ledger(&game.season)
        .last()
        .is_some_and(|n| n.options_left.len() > 1);
    let mut followup = Draft::new().content(claimed_text(&game, user)).ephemeral();
    if can_bet {
        followup = followup.components(ui::claim_followup_buttons(round, i.message.id.get()));
    }
    i.create_followup(ctx, followup).await?;
    Ok(())
}

/// Validates and prepares the Place a Bet menu in one transaction (blocking closed seasons and
/// `< 2` option wheels before auto-claiming so no phantom claim is written).
fn prepare_place_menu_in_tx(
    conn: &mut Connection,
    guild: u64,
    round: i64,
    user: u64,
) -> Result<(Game, bool)> {
    let tx = conn.transaction()?;
    let mut game = open_round(&tx, guild, round)?;
    if ledger::is_season_over(&game.season) {
        return Err(user_error("This season is complete — betting is closed."));
    }
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;
    if current.options_left.is_empty() {
        return Err(user_error(
            "Nobody is on the wheel yet. Admins can add players in /wheel admin.",
        ));
    }
    if current.options_left.len() <= 1 {
        return Err(user_error(
            "Need at least 2 options on the wheel before betting.",
        ));
    }
    let mut auto_claimed = false;
    let money = current.money(user);
    if money <= 0 && store::claim(&tx, round, user)? {
        game.season = store::load_season(&tx, game.season.id)?;
        auto_claimed = true;
    }
    tx.commit()?;
    Ok((game, auto_claimed))
}

/// Place Bet, Remove Bet and Set Winner: a private menu to pick a user.
/// When `in_place` is true (invoked from an ephemeral message like Claim followup or bet slip),
/// updates that ephemeral message in place instead of spawning a fresh ephemeral reply.
async fn open_menu(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    kind: PickKind,
    round: i64,
    status_message: MessageId,
    in_place: bool,
) -> Result<()> {
    if kind == PickKind::Winner {
        require_admin(ctx, i.user.id, "pick winners")?;
    }
    let user = i.user.id.get();
    let (game, auto_claimed) = if kind == PickKind::Place {
        ctx.db
            .call(move |conn| prepare_place_menu_in_tx(conn, guild.get(), round, user))
            .await?
    } else {
        ctx.db
            .read(move |conn| {
                let game = open_round(conn, guild.get(), round)?;
                if ledger::is_season_over(&game.season) {
                    return Err(user_error("This season is complete — betting is closed."));
                }
                Ok((game, false))
            })
            .await?
    };
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;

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
        PickKind::Winner => {
            if current.options_left.len() == 1 {
                return Err(user_error(
                    "Need at least 2 options on the wheel before picking a winner.",
                ));
            }
            current.options_left.clone()
        }
    };
    if choices.is_empty() {
        return Err(user_error(match kind {
            PickKind::Remove => "You don't have any bets in this round.",
            _ => "Nobody is on the wheel yet. Admins can add players in /wheel admin.",
        }));
    }

    if in_place {
        i.defer(ctx).await?;
    } else {
        i.defer_ephemeral(ctx).await?;
    }
    let my_bets: Vec<_> = game.season.rounds[game.latest()]
        .bets
        .iter()
        .filter(|b| b.by == user)
        .cloned()
        .collect();
    let mut lookup_ids = choices.clone();
    for b in &my_bets {
        if !lookup_ids.contains(&b.on) {
            lookup_ids.push(b.on);
        }
    }
    let names = names::lookup(ctx, guild, &lookup_ids).await;
    // Under each name: the movie, or for Remove bet how much is on it.
    let descriptions: HashMap<u64, String> = match kind {
        PickKind::Remove => my_bets
            .iter()
            .map(|b| (b.on, format!("Your bet: {}", b.amount)))
            .collect(),
        _ => game.season.movies.clone(),
    };
    let (mut content, menu) = ui::pick_menu(
        kind,
        round,
        status_message.get(),
        &choices,
        &names,
        &descriptions,
    );
    // In a sealed round (or whenever the player already bet), remind them privately of their
    // own current pick so they can see or change it without exposing anything publicly.
    if kind == PickKind::Place && !my_bets.is_empty() {
        let summary: Vec<String> = my_bets
            .iter()
            .map(|b| format!("**{}** ({})", ui::name(&names, b.on), b.amount))
            .collect();
        let label = match (game.season.rules.sealed_bets(), my_bets.len()) {
            (true, 1) => "Your sealed bet",
            (true, _) => "Your sealed bets",
            (false, 1) => "Your current bet",
            (false, _) => "Your current bets",
        };
        content = format!("{content}\n-# {label}: {}", summary.join(", "));
    }
    if auto_claimed {
        let start_bonus = if is_first_round_with_start_bonus(&game, user) {
            format!(" (+{STARTING_BALANCE} starting balance)")
        } else {
            String::new()
        };
        content = format!("✅ Auto-claimed {CLAIM}{start_bonus}!\n{content}");
    }
    let menu = Draft::new().content(content).components(menu);
    i.edit_response(ctx, menu).await?;
    if auto_claimed {
        edit_status(
            ctx,
            i.channel_id,
            status_message,
            guild,
            &game,
            game.latest(),
        )
        .await;
    }
    Ok(())
}

fn remove_bet_in_tx(
    conn: &mut Connection,
    guild: u64,
    round: i64,
    user: u64,
    on: u64,
) -> Result<Game> {
    let tx = conn.transaction()?;
    let game = open_round(&tx, guild, round)?;
    if ledger::is_season_over(&game.season) {
        return Err(user_error("This season is complete — betting is closed."));
    }
    if !store::remove_bet(&tx, round, user, on)? {
        return Err(user_error("That bet is already gone."));
    }
    let season = store::load_season(&tx, game.season.id)?;
    tx.commit()?;
    Ok(Game {
        season,
        active: true,
    })
}

/// Removes the user's bet on `on` directly from the bet slip and refreshes the slip + status.
async fn remove_from_slip(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round: i64,
    on: u64,
    message: MessageId,
) -> Result<()> {
    let user = i.user.id.get();
    let game = ctx
        .db
        .call(move |conn| remove_bet_in_tx(conn, guild.get(), round, user, on))
        .await?;
    info!("removed the bet on {on} from bet slip");
    i.defer(ctx).await?;
    let slip = slip(
        ctx,
        guild,
        &game,
        user,
        on,
        message.get(),
        Some("↩️ Removed your bet."),
    )
    .await?;
    i.edit_response(ctx, slip).await?;
    edit_status(ctx, i.channel_id, message, guild, &game, game.latest()).await;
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
                .read(move |conn| open_round(conn, guild.get(), round))
                .await?;
            if ledger::is_season_over(&game.season) {
                return Err(user_error("This season is complete — betting is closed."));
            }
            let numbers = ledger(&game.season);
            let current = numbers.last().context("a season has rounds")?;
            if current.options_left.len() <= 1 {
                return Err(user_error(
                    "Need at least 2 options on the wheel before betting.",
                ));
            }
            if !current.options_left.contains(&on) {
                return Err(user_error("That option isn't on the wheel any more."));
            }
            i.defer(ctx).await?;
            let slip = slip(ctx, guild, &game, user, on, message.get(), None).await?;
            i.edit_response(ctx, slip).await?;
        }
        PickKind::Remove => {
            let game = ctx
                .db
                .call(move |conn| remove_bet_in_tx(conn, guild.get(), round, user, on))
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
                .read(move |conn| open_round(conn, guild.get(), round))
                .await?;
            if ledger::is_season_over(&game.season) {
                return Err(user_error("This season is already complete."));
            }
            let numbers = ledger(&game.season);
            let current = numbers.last().context("a season has rounds")?;
            if current.options_left.len() <= 1 {
                return Err(user_error(
                    "Need at least 2 options on the wheel before picking a winner.",
                ));
            }
            if !current.options_left.contains(&on) {
                return Err(user_error("That option isn't on the wheel any more."));
            }
            let ends_season = current.options_left.len() <= 2;
            let round_number = game.season.rounds[game.latest()].number;
            let names = names::lookup(ctx, guild, &[on]).await;
            let winner_name = ui::name(&names, on);
            let movie = game.season.movies.get(&on).map(String::as_str);
            let winner_label = ui::with_movie(winner_name, movie);
            let (text, row) = ui::winner_confirmation(
                round,
                round_number,
                on,
                &winner_label,
                message.get(),
                ends_season,
            );
            i.create_response(
                ctx,
                Response::UpdateMessage(Draft::new().content(text).components(row)),
            )
            .await?;
        }
    }
    Ok(())
}

fn commit_winner_in_tx(
    conn: &mut Connection,
    guild: u64,
    round: i64,
    on: u64,
    at: i64,
) -> Result<Game> {
    let tx = conn.transaction()?;
    let game = open_round(&tx, guild, round)?;
    if ledger::is_season_over(&game.season) {
        return Err(user_error("This season is already complete."));
    }
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;
    if current.options_left.len() <= 1 {
        return Err(user_error(
            "Need at least 2 options on the wheel before picking a winner.",
        ));
    }
    if !current.options_left.contains(&on) {
        return Err(user_error("That option isn't on the wheel any more."));
    }
    let remaining_after = current.options_left.iter().filter(|&&o| o != on).count();
    if remaining_after > 1 {
        store::set_winner(&tx, round, on, at)?;
    } else {
        store::resolve_round(&tx, round, on, at)?;
    }
    let season = store::load_season(&tx, game.season.id)?;
    tx.commit()?;
    Ok(Game {
        season,
        active: true,
    })
}

/// Commits the confirmed winner selection, posts a spoiler-safe teaser + next round card
/// (or final balance history chart when only 1 option remains), and remembers the posted
/// follow-up message ID so `Undo Winner` can clean it up.
async fn commit_winner(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round: i64,
    on: u64,
    message: MessageId,
) -> Result<()> {
    require_admin(ctx, i.user.id, "pick winners")?;
    let game = ctx
        .db
        .call(move |conn| commit_winner_in_tx(conn, guild.get(), round, on, now()))
        .await?;
    let resolved = game
        .season
        .rounds
        .iter()
        .position(|r| r.id == round)
        .context("resolved round missing after set_winner")?;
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
    let teaser = winner_teaser(&game.season, resolved);
    if ledger::is_season_over(&game.season) {
        match post_history(ctx, i.channel_id, guild, &game.season, Some(&teaser)).await {
            Ok(Some(msg_id)) => {
                NEXT_ROUND_MESSAGES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(round, (i.channel_id, msg_id));
            }
            Ok(None) => {}
            Err(err) => {
                warn!("couldn't post the season balance history: {err:#}");
            }
        }
    } else {
        // The channel only saw a blurred picture so far: open the new round under it,
        // with its buttons, so nobody has to press View Current Round first.
        let next = game.season.rounds[game.latest()].number;
        let line = format!(
            "{teaser} Click the blurred card above to reveal! Round {next} is open: claim and bet below."
        );
        match post_status(ctx, i.channel_id, guild, &game, game.latest(), &line).await {
            Ok(next_msg) => {
                NEXT_ROUND_MESSAGES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(round, (i.channel_id, next_msg));
            }
            Err(err) => {
                warn!("couldn't post the new round: {err:#}");
            }
        }
    }
    Ok(())
}

/// Builds a spoiler-safe one-line teaser for a newly resolved round (pot size and how many
/// bettors backed the winner, without naming the winner or their movie).
fn winner_teaser(season: &Season, resolved_index: usize) -> String {
    let round = &season.rounds[resolved_index];
    let numbers = ledger(season);
    let led = &numbers[resolved_index];
    let winning_bettors = round
        .winner
        .map(|w| round.bets.iter().filter(|b| b.on == w).count())
        .unwrap_or(0);
    let detail = match led.rules {
        Rules::Pool => {
            if winning_bettors == 0 {
                if led.pot > 0 {
                    if ledger::is_season_over(season) && resolved_index + 1 == season.rounds.len() {
                        format!(
                            "nobody backed the winner (pot of {} went unclaimed)!",
                            led.pot
                        )
                    } else {
                        format!(
                            "nobody backed the winner (pot of {} carries over)!",
                            led.pot
                        )
                    }
                } else {
                    "nobody backed the winner!".to_string()
                }
            } else if winning_bettors == 1 {
                format!("1 lucky bettor took the pot of {}!", led.pot)
            } else {
                format!(
                    "{} split the pot of {}!",
                    count(winning_bettors, "lucky bettor"),
                    led.pot
                )
            }
        }
        Rules::Classic => {
            if winning_bettors == 0 {
                "nobody called it!".to_string()
            } else {
                format!("{} called it!", count(winning_bettors, "bettor"))
            }
        }
    };
    format!("🎲 Round {} is over — {detail}", round.number)
}

fn undo_winner_in_tx(
    conn: &mut Connection,
    guild: u64,
    round: i64,
) -> Result<(Game, Option<(u64, u64)>)> {
    let tx = conn.transaction()?;
    let game = active_game(&tx, guild)?;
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
    let remembered = store::status_message(&tx, guild)?;
    store::undo_winner(&tx, round)?;
    let season = store::load_season(&tx, game.season.id)?;
    tx.commit()?;
    Ok((
        Game {
            season,
            active: true,
        },
        remembered,
    ))
}

/// "Undo Winner" on a resolved round.
async fn undo(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, round: i64) -> Result<()> {
    require_admin(ctx, i.user.id, "undo a winner")?;
    let g = guild.get();
    let (game, remembered_status) = ctx
        .db
        .call(move |conn| undo_winner_in_tx(conn, g, round))
        .await?;
    let round_num = game.season.rounds[game.latest()].number;
    info!("undid the winner of round {round_num}");
    ctx.publish(BotEvent::WheelRoundUndone {
        guild_id: guild,
        season: game.season.number,
        round: round_num,
    });

    // Looking up names and drawing can take longer than Discord waits for an answer.
    i.defer(ctx).await?;
    update_status(ctx, i, guild, &game, game.latest()).await?;
    remember_status(ctx, guild, i.channel_id, i.message.id).await;

    // Delete (or void) any orphaned Round N+1 or season-complete history message that was
    // posted when this winner was set.
    let fallback = remembered_status.and_then(|(ch, msg)| {
        let msg_id = MessageId::new(msg);
        (msg_id != i.message.id).then_some((ChannelId::new(ch), msg_id))
    });
    cleanup_resolved_followup(ctx, round, round_num, fallback).await;
    Ok(())
}

/// `◀️ Prev` / `Next ▶️`: switches this status message to another round of the same season.
async fn navigate_round(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    season_id: i64,
    index: usize,
) -> Result<()> {
    let g = guild.get();
    let game = ctx
        .db
        .read(move |conn| {
            if !store::seasons(conn, g)?.iter().any(|s| s.id == season_id) {
                return Err(user_error("That season isn't from this server."));
            }
            let season = store::load_season(conn, season_id)?;
            let active = store::active_season(conn, g)? == Some(season_id);
            Ok(Game { season, active })
        })
        .await?;
    let clamped = index.min(game.latest());
    i.defer(ctx).await?;
    update_status(ctx, i, guild, &game, clamped).await?;
    Ok(())
}

/// `📈 Balance Graph`: renders the season's balance history chart ephemerally.
async fn show_graph(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    season_id: i64,
) -> Result<()> {
    let g = guild.get();
    let season = ctx
        .db
        .read(move |conn| {
            if !store::seasons(conn, g)?.iter().any(|s| s.id == season_id) {
                return Err(user_error("That season isn't from this server."));
            }
            Ok(store::load_season(conn, season_id)?)
        })
        .await?;
    let history = ledger::balance_history(&season);
    if history.rounds.is_empty() || history.players.is_empty() {
        return Err(user_error(
            "No balance history yet — check back after Round 1 is resolved!",
        ));
    }
    i.defer_ephemeral(ctx).await?;
    let png = history_png(ctx, guild, &season).await?;
    let draft = Draft::new()
        .content(format!("📈 **Season {} Balance History**", season.number))
        .file("wheel-history.png", png);
    i.edit_response(ctx, draft).await?;
    Ok(())
}

/// "Help": the rules of the season this status message shows, privately.
async fn help(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId, season: i64) -> Result<()> {
    let rules = ctx
        .db
        .read(move |conn| {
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
        .read(move |conn| Ok(store::chosen_names(conn, guild.get())?.remove(&user)))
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
        .read(move |conn| Ok(store::active_season(conn, guild.get())?))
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

/// Whether `user` just received the season's one-time starting balance in the latest round.
fn is_first_round_with_start_bonus(game: &Game, user: u64) -> bool {
    game.season.rules.starting_balance() > 0
        && ledger::first_round(&game.season).get(&user) == Some(&game.latest())
}

/// The private note after Claim: what the player has now and the bet that avoids the tax.
fn claimed_text(game: &Game, user: u64) -> String {
    let numbers = ledger(&game.season);
    let bonus = if is_first_round_with_start_bonus(game, user) {
        format!(" (+{STARTING_BALANCE} starting balance)")
    } else {
        String::new()
    };
    let latest = numbers.last();
    let betting_open = latest.is_some_and(|n| n.options_left.len() > 1);
    match latest.and_then(|n| n.standing(user)) {
        Some(s) if betting_open => format!(
            "Claimed {CLAIM}{bonus}! You have {} this round. Bet at least {} ({TAX_THRESHOLD}%) to avoid the tax.",
            s.money,
            s.safe_bet()
        ),
        Some(s) => format!(
            "Claimed {CLAIM}{bonus}! You have {} this round. Betting opens once at least 2 options are on the wheel.",
            s.money,
        ),
        None => format!("Claimed {CLAIM}{bonus}!"),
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

    #[test]
    fn winner_teaser_is_spoiler_safe_and_reports_pot_or_carryover() {
        use super::super::ledger::{Bet, Round};
        let season = Season {
            id: 1,
            number: 1,
            rules: Rules::Pool,
            options: vec![1, 2, 3],
            movies: [(2, "SecretMovie".to_string())].into(),
            rounds: vec![
                Round {
                    id: 1,
                    number: 1,
                    winner: Some(2),
                    claims: vec![1, 2, 3],
                    bets: vec![
                        Bet {
                            by: 1,
                            on: 2,
                            amount: 40,
                        },
                        Bet {
                            by: 3,
                            on: 1,
                            amount: 60,
                        },
                    ],
                },
                Round {
                    id: 2,
                    number: 2,
                    ..Round::default()
                },
            ],
        };
        let teaser = winner_teaser(&season, 0);
        assert!(teaser.contains("Round 1 is over"), "{teaser}");
        assert!(teaser.contains("1 lucky bettor"), "{teaser}");
        assert!(!teaser.contains("SecretMovie"), "{teaser}");

        // Mid-season with 0 winning bettors: carries over.
        let mut mid_carry = season.clone();
        mid_carry.rounds[0].winner = Some(3);
        let mid_teaser = winner_teaser(&mid_carry, 0);
        assert!(mid_teaser.contains("carries over"), "{mid_teaser}");

        // Final round of a completed season with 0 winning bettors: unclaimed, NOT carries over.
        let final_unclaimed = Season {
            id: 2,
            number: 2,
            rules: Rules::Pool,
            options: vec![1, 2],
            movies: [(2, "FinaleMovie".to_string())].into(),
            rounds: vec![Round {
                id: 1,
                number: 1,
                winner: Some(2),
                claims: vec![1, 2],
                bets: vec![Bet {
                    by: 1,
                    on: 1,
                    amount: 120,
                }],
            }],
        };
        let final_teaser = winner_teaser(&final_unclaimed, 0);
        assert!(final_teaser.contains("went unclaimed"), "{final_teaser}");
        assert!(
            !final_teaser.contains("carries over"),
            "final round must not say pot carries over: {final_teaser}"
        );
        assert!(!final_teaser.contains("FinaleMovie"), "{final_teaser}");
    }

    #[test]
    fn tx_flows_cover_fresh_one_option_auto_claim_other_amount_finale_and_undo() {
        use crate::core::db::test_connection;

        const GUILD: u64 = 42;
        const ALICE: u64 = 1;
        const BOB: u64 = 2;
        const CHARLIE: u64 = 3;

        let mut conn = test_connection("wheel", store::MIGRATIONS);
        let season_id = store::start_season(&conn, GUILD, &[ALICE], 100).unwrap();
        let r1 = store::load_season(&conn, season_id).unwrap().rounds[0].id;

        // 1. Fresh 1-option Pool season: Bet menu is rejected BEFORE auto-claiming!
        let err = prepare_place_menu_in_tx(&mut conn, GUILD, r1, ALICE)
            .err()
            .expect("1-option wheel must block betting")
            .to_string();
        assert!(err.contains("at least 2 options"), "{err}");
        assert!(
            store::load_season(&conn, season_id).unwrap().rounds[0]
                .claims
                .is_empty(),
            "blocked bet menu must not write a phantom claim"
        );

        // Claim still succeeds on a fresh 1-option wheel, announces +500 starting balance,
        // and explains betting opens at 2 options (no tax prompt).
        let (claimed_game, newly_claimed) = claim_in_tx(&mut conn, GUILD, r1, ALICE).unwrap();
        assert!(newly_claimed);
        let note = claimed_text(&claimed_game, ALICE);
        assert!(note.contains("+500 starting balance"), "{note}");
        assert!(note.contains("at least 2 options"), "{note}");
        assert!(!note.contains("avoid the tax"), "{note}");

        // 2. Add Bob and Charlie (now 3 options); Bob uses Bet menu which auto-claims (+500 + 100 = 600).
        store::add_option(&conn, season_id, BOB).unwrap();
        store::add_option(&conn, season_id, CHARLIE).unwrap();
        let (game, auto_claimed) = prepare_place_menu_in_tx(&mut conn, GUILD, r1, BOB).unwrap();
        assert!(auto_claimed);
        assert!(is_first_round_with_start_bonus(&game, BOB));
        assert_eq!(ledger(&game.season)[0].money(BOB), 600);

        // 3. Place 1 sealed bet on Bob for Alice; validate_other_amount blocks 2nd option Charlie
        // and removed option 99, while allowing edits on Bob.
        let (after_bet, amt) = place_bet_in_tx(&mut conn, GUILD, r1, ALICE, BOB, "150").unwrap();
        assert_eq!(amt, 150);
        assert_eq!(
            validate_other_amount(&after_bet.season, ALICE, BOB).unwrap(),
            (600, 300, 150)
        );
        let second_err = validate_other_amount(&after_bet.season, ALICE, CHARLIE)
            .unwrap_err()
            .to_string();
        assert!(second_err.contains("1 option"), "{second_err}");
        let removed_err = validate_other_amount(&after_bet.season, ALICE, 99)
            .unwrap_err()
            .to_string();
        assert!(removed_err.contains("isn't on the wheel"), "{removed_err}");

        // Removing bet works while open.
        let after_rm = remove_bet_in_tx(&mut conn, GUILD, r1, ALICE, BOB).unwrap();
        assert!(after_rm.season.rounds[0].bets.is_empty());
        place_bet_in_tx(&mut conn, GUILD, r1, ALICE, CHARLIE, "200").unwrap();

        // 4. Mid-season resolve (3 -> 2 options left): opens Round 2!
        let after_r1 = commit_winner_in_tx(&mut conn, GUILD, r1, ALICE, 200).unwrap();
        assert!(!ledger::is_season_over(&after_r1.season));
        assert_eq!(after_r1.season.rounds.len(), 2);
        let r2 = after_r1.season.rounds[1].id;

        // Round 2 claim for Alice does NOT award starting balance a second time.
        let (r2_claimed, ok) = claim_in_tx(&mut conn, GUILD, r2, ALICE).unwrap();
        assert!(ok);
        assert!(!is_first_round_with_start_bonus(&r2_claimed, ALICE));
        assert!(!claimed_text(&r2_claimed, ALICE).contains("starting balance"));

        // 5. Final round resolve (2 -> 1 option left): calls resolve_round (NO Round 3 opened!).
        let after_r2 = commit_winner_in_tx(&mut conn, GUILD, r2, BOB, 300).unwrap();
        assert!(ledger::is_season_over(&after_r2.season));
        assert_eq!(after_r2.season.rounds.len(), 2);
        assert_eq!(after_r2.season.rounds[1].winner, Some(BOB));
        assert_eq!(ledger::undoable_round(&after_r2.season), Some(1));

        // Undo Winner on the completed final round reopens Round 2 cleanly.
        let (reopened, _) = undo_winner_in_tx(&mut conn, GUILD, r2).unwrap();
        assert!(!ledger::is_season_over(&reopened.season));
        assert_eq!(reopened.season.rounds.len(), 2);
        assert_eq!(reopened.season.rounds[1].winner, None);

        // 6. Mid-round option removal leaving 1 option on an open round: season is over, so
        // Claim, Bet, Remove bet, Other amount, and Winner are all blocked!
        place_bet_in_tx(&mut conn, GUILD, r2, ALICE, BOB, "100").unwrap();
        store::remove_option(&conn, season_id, CHARLIE).unwrap();
        let closed_season = store::load_season(&conn, season_id).unwrap();
        assert!(ledger::is_season_over(&closed_season));
        assert!(claim_in_tx(&mut conn, GUILD, r2, BOB).is_err());
        assert!(prepare_place_menu_in_tx(&mut conn, GUILD, r2, BOB).is_err());
        assert!(remove_bet_in_tx(&mut conn, GUILD, r2, ALICE, BOB).is_err());
        assert!(validate_other_amount(&closed_season, ALICE, BOB).is_err());
        assert!(commit_winner_in_tx(&mut conn, GUILD, r2, BOB, 400).is_err());
    }

    #[test]
    fn next_round_messages_is_capped_at_128_and_evicts_oldest() {
        let mut cache = NextRoundMessages::default();
        let ch = ChannelId::new(10);
        for round in 1..=(MAX_NEXT_ROUND_MESSAGES as i64 + 5) {
            cache.insert(round, (ch, MessageId::new(round as u64 + 1000)));
        }
        assert_eq!(cache.entries.len(), MAX_NEXT_ROUND_MESSAGES);
        assert_eq!(cache.order.len(), MAX_NEXT_ROUND_MESSAGES);
        // Oldest 5 entries (1..=5) were evicted.
        for evicted in 1..=5 {
            assert!(cache.remove(evicted).is_none());
        }
        // Newer entries remain removable.
        assert_eq!(cache.remove(6), Some((ch, MessageId::new(1006))));
        assert_eq!(
            cache.remove(MAX_NEXT_ROUND_MESSAGES as i64 + 5),
            Some((ch, MessageId::new(MAX_NEXT_ROUND_MESSAGES as u64 + 1005)))
        );
    }
}
