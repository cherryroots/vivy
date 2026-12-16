//! Running Connect 4 matches: `/games connect4` starts a solo vs Vivy or 1v1 PvP match,
//! renders a crisp SVG→PNG board in ~15ms, and updates live on button presses.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::user::User;

use super::game::{Difficulty, GameState, GameStatus, Piece};
use super::render::render_board_png;
use super::stats;
use super::ui::{
    Action, board_card, can_join_open_table, cancelled_card, next_difficulty, parse_action,
    resign_confirm_card,
};
use crate::core::events::BotEvent;
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{ChannelId, Draft, MessageId, member_name, no_pings};

/// Finished Connect 4 games older than this are pruned from memory.
const FINISHED_GAME_TTL: Duration = Duration::from_secs(3600);
/// Unfinished Connect 4 games with no activity for this long are pruned from memory.
const INACTIVE_GAME_TTL: Duration = Duration::from_secs(24 * 3600);

struct ActiveGame {
    state: Mutex<GameState>,
    updated_at: Mutex<Instant>,
    busy: AtomicBool,
}

static GAMES: LazyLock<Mutex<HashMap<ChannelId, Arc<ActiveGame>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct BusyGuard<'a>(&'a AtomicBool);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Removes a reserved channel slot from `GAMES` if game creation fails before posting.
struct ChannelSlotGuard {
    channel: ChannelId,
    game_id: u32,
    committed: bool,
}

impl ChannelSlotGuard {
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for ChannelSlotGuard {
    fn drop(&mut self) {
        if !self.committed {
            let mut games = GAMES.lock().unwrap_or_else(|e| e.into_inner());
            if games
                .get(&self.channel)
                .is_some_and(|g| g.state.lock().unwrap().game_id == self.game_id)
            {
                games.remove(&self.channel);
            }
        }
    }
}

fn prune_stale_games(games: &mut HashMap<ChannelId, Arc<ActiveGame>>, now: Instant) {
    games.retain(|_, active| {
        if active.busy.load(Ordering::Acquire) {
            return true;
        }
        let finished = active
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_finished();
        let updated = *active.updated_at.lock().unwrap_or_else(|e| e.into_inner());
        let ttl = if finished {
            FINISHED_GAME_TTL
        } else {
            INACTIVE_GAME_TTL
        };
        now.saturating_duration_since(updated) < ttl
    });
}

fn reserve_channel_slot(
    channel: ChannelId,
    active: Arc<ActiveGame>,
    game_id: u32,
) -> std::result::Result<ChannelSlotGuard, &'static str> {
    let mut games = GAMES.lock().unwrap_or_else(|e| e.into_inner());
    prune_stale_games(&mut games, Instant::now());
    if let Some(existing) = games.get(&channel)
        && (!existing
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_finished()
            || existing.busy.load(Ordering::Acquire))
    {
        return Err(
            "A Connect 4 game is already running in this channel. Finish or resign it first!",
        );
    }
    games.insert(channel, active);
    Ok(ChannelSlotGuard {
        channel,
        game_id,
        committed: false,
    })
}

#[derive(CommandOption, CreateOption, Clone, Copy, Debug)]
pub enum DifficultyChoice {
    #[option(name = "Easy", value = "easy")]
    Easy,
    #[option(name = "Medium (Default)", value = "medium")]
    Medium,
    #[option(name = "Hard", value = "hard")]
    Hard,
}

impl From<DifficultyChoice> for Difficulty {
    fn from(choice: DifficultyChoice) -> Self {
        match choice {
            DifficultyChoice::Easy => Difficulty::Easy,
            DifficultyChoice::Medium => Difficulty::Medium,
            DifficultyChoice::Hard => Difficulty::Hard,
        }
    }
}

/// `/games connect4`: play Connect 4 against a friend or Vivy.
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "connect4",
    desc = "Play Connect 4 (4 in a row) against a friend or Vivy!"
)]
pub struct Connect4 {
    /// Challenge another server member (leave empty to play against Vivy).
    pub opponent: Option<User>,
    /// AI difficulty when playing against Vivy (default: Medium).
    pub difficulty: Option<DifficultyChoice>,
}

pub async fn connect4(ctx: &CommandCtx, args: Connect4) -> Result<()> {
    let channel = ctx.channel_id();
    let author = ctx.author();
    let red_id = author.id;

    let (yellow_id, yellow_name) = match args.opponent {
        Some(opp) => {
            if opp.id == red_id {
                return Err(user_error(
                    "You can't challenge yourself! Leave `opponent` empty to play against Vivy.",
                ));
            }
            if opp.bot && opp.id != ctx.bot.bot_id {
                return Err(user_error(
                    "Bots can't play Connect 4 — pick a human opponent, or leave `opponent` empty to play Vivy!",
                ));
            }
            if opp.id == ctx.bot.bot_id {
                (None, ctx.bot.bot_name.clone())
            } else {
                let name = match ctx.guild_id() {
                    Some(g) => ctx
                        .bot
                        .member_name(g, opp.id)
                        .await
                        .unwrap_or_else(|| opp.global_name.unwrap_or(opp.name)),
                    None => opp.global_name.unwrap_or(opp.name),
                };
                (Some(opp.id.get()), name)
            }
        }
        None => (None, ctx.bot.bot_name.clone()),
    };

    let red_name = match ctx.guild_id() {
        Some(g) => ctx.bot.member_name(g, red_id).await.unwrap_or_else(|| {
            author
                .global_name
                .clone()
                .unwrap_or_else(|| author.name.clone())
        }),
        None => author
            .global_name
            .clone()
            .unwrap_or_else(|| author.name.clone()),
    };

    let difficulty = args.difficulty.map(Difficulty::from).unwrap_or_default();
    let game_id = fastrand::u32(1..=u32::MAX);
    let state = GameState::new(
        game_id,
        Some(red_id.get()),
        red_name,
        yellow_id,
        yellow_name,
        difficulty,
    );

    let active = Arc::new(ActiveGame {
        state: Mutex::new(state.clone()),
        updated_at: Mutex::new(Instant::now()),
        busy: AtomicBool::new(true),
    });
    let mut slot_guard =
        reserve_channel_slot(channel, Arc::clone(&active), game_id).map_err(user_error)?;
    let _busy_guard = BusyGuard(&active.busy);

    let render_state = state.clone();
    let png = tokio::task::spawn_blocking(move || render_board_png(&render_state)).await??;
    let card = board_card(&state, png);

    ctx.send(card).await?;
    slot_guard.commit();
    info!(game_id, channel = %channel, "Started Connect 4 game");
    Ok(())
}

/// Handles all button presses routed from `Games::on_component` with prefix `c4:`.
pub async fn on_component(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some((game_id, action)) = parse_action(action) else {
        return Ok(());
    };

    let active = GAMES
        .lock()
        .unwrap()
        .get(&interaction.channel_id)
        .cloned()
        .filter(|g| g.state.lock().unwrap().game_id == game_id);

    let Some(active) = active else {
        return tell_ephemeral(bot, interaction, "This Connect 4 game is no longer active.").await;
    };

    let user_id = interaction.user.id;
    let is_admin = bot.can_admin(user_id);

    if action == Action::CancelResign {
        interaction
            .create_response(
                bot,
                Response::UpdateMessage(
                    Draft::new()
                        .content("Resign cancelled — keep playing!")
                        .components(Vec::new()),
                ),
            )
            .await?;
        return Ok(());
    }

    if action == Action::Resign {
        let check = {
            let state = active.state.lock().unwrap();
            if state.is_finished() {
                Err("This game has already ended.".to_string())
            } else if state.piece_of_user(user_id.get()).is_some() {
                Ok(false)
            } else if is_admin {
                Ok(true)
            } else {
                Err("Only players in this game can resign.".to_string())
            }
        };
        return match check {
            Ok(is_admin_cancel) => {
                interaction
                    .create_response(
                        bot,
                        Response::Message(resign_confirm_card(
                            game_id,
                            interaction.message.id.get(),
                            is_admin_cancel,
                        )),
                    )
                    .await
            }
            Err(msg) => tell_ephemeral(bot, interaction, &msg).await,
        };
    }

    if active.busy.swap(true, Ordering::AcqRel) {
        return tell_ephemeral(bot, interaction, "Hang on — processing the last move!").await;
    }
    let _guard = BusyGuard(&active.busy);

    match action {
        Action::Drop(col) => handle_drop(bot, interaction, &active, user_id.get(), col).await,
        Action::Join => handle_join(bot, interaction, &active, user_id.get()).await,
        Action::ConfirmResign(board_msg_id) => {
            handle_confirm_resign(
                bot,
                interaction,
                &active,
                user_id.get(),
                is_admin,
                MessageId::new(board_msg_id),
            )
            .await
        }
        Action::Rematch => handle_rematch(bot, interaction, &active, user_id.get()).await,
        Action::NextDifficulty => {
            handle_next_difficulty(bot, interaction, &active, user_id.get()).await
        }
        Action::Resign | Action::CancelResign => unreachable!(),
    }
}

async fn handle_join(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let nick = interaction.member.as_ref().and_then(|m| m.nick.as_deref());
    let joiner_name = member_name(nick, &interaction.user).to_string();

    let next_state = {
        let state = active.state.lock().unwrap();
        if !can_join_open_table(&state) {
            Err("This table is no longer open to join.".to_string())
        } else if state.red_player == Some(user_id) {
            Err(
                "You're already 🔴 Red! Drop a disc to play Vivy, or let someone else join as 🟡."
                    .to_string(),
            )
        } else {
            let mut copy = state.clone();
            copy.yellow_player = Some(user_id);
            copy.yellow_name = joiner_name;
            Ok(copy)
        }
    };
    let updated = match next_state {
        Ok(s) => s,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction.defer(bot).await?;
    let render_copy = updated.clone();
    let png = tokio::task::spawn_blocking(move || render_board_png(&render_copy)).await??;
    let card = board_card(&updated, png);
    interaction.edit_response(bot, card).await?;

    *active.state.lock().unwrap() = updated;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_next_difficulty(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let next_state = {
        let state = active.state.lock().unwrap();
        if !state.is_finished() || !state.is_vs_ai() {
            Err("Difficulty can only be changed between vs-Vivy games.".to_string())
        } else if state.piece_of_user(user_id).is_none() && !bot.can_admin(interaction.user.id) {
            Err("Only players from this match can change the rematch difficulty.".to_string())
        } else {
            let mut copy = state.clone();
            copy.difficulty = next_difficulty(copy.difficulty);
            Ok(copy)
        }
    };
    let updated = match next_state {
        Ok(s) => s,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction.defer(bot).await?;
    let render_copy = updated.clone();
    let png = tokio::task::spawn_blocking(move || render_board_png(&render_copy)).await??;
    let card = board_card(&updated, png);
    interaction.edit_response(bot, card).await?;

    *active.state.lock().unwrap() = updated;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_drop(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
    col: usize,
) -> Result<()> {
    let next_state = {
        let state = active.state.lock().unwrap();
        if state.status != GameStatus::Playing {
            Err("This game has already finished! Click **Rematch** to play again.".to_string())
        } else if state.player_of(state.turn) != Some(user_id) {
            let who = match state.player_of(state.turn) {
                Some(uid) => format!("<@{uid}>"),
                None => state.name_of(state.turn).to_string(),
            };
            Err(format!("It's {who}'s turn!"))
        } else if state.board.is_col_full(col) {
            Err(format!("Column {} is already full!", col + 1))
        } else {
            Ok(state.clone())
        }
    };

    let mut working = match next_state {
        Ok(s) => s,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    // Defer before blocking depth-7 AI search + PNG render so Discord's 3s ACK limit never trips.
    interaction.defer(bot).await?;

    // Apply player's move, optional AI reply, and render board PNG off the async thread.
    let (updated, png) =
        tokio::task::spawn_blocking(move || -> anyhow::Result<(GameState, Vec<u8>)> {
            working.play_column(col);
            if working.is_ai_turn() {
                working.play_ai_turn();
            }
            let png = render_board_png(&working)?;
            Ok((working, png))
        })
        .await??;

    let card = board_card(&updated, png);
    let finished = updated.is_finished().then(|| updated.clone());

    // Edit the Discord message before committing state/stats so a failed HTTP update cannot
    // desync the in-memory board from what players see.
    interaction.edit_response(bot, card).await?;

    *active.state.lock().unwrap() = updated;
    *active.updated_at.lock().unwrap() = Instant::now();

    if let Some(finished_state) = finished {
        record_finished(bot, interaction, finished_state).await;
    }

    Ok(())
}

async fn handle_confirm_resign(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
    is_admin: bool,
    board_msg_id: MessageId,
) -> Result<()> {
    let next_state = {
        let state = active.state.lock().unwrap();
        if state.is_finished() {
            Err("This game has already ended.".to_string())
        } else if let Some(piece) = state.piece_of_user(user_id) {
            let mut copy = state.clone();
            copy.resign(piece);
            Ok((copy, true, "🏳️ You resigned the Connect 4 match."))
        } else if is_admin {
            // Non-player admin cancels/voids the match without recording stats.
            let mut copy = state.clone();
            let loser = copy.turn;
            copy.resign(loser);
            Ok((copy, false, "🛑 Connect 4 match cancelled."))
        } else {
            Err("Only players in this game can resign.".to_string())
        }
    };

    let (updated, is_player_resign, ack_text) = match next_state {
        Ok(s) => s,
        Err(msg) => {
            interaction
                .create_response(
                    bot,
                    Response::UpdateMessage(Draft::new().content(msg).components(Vec::new())),
                )
                .await?;
            return Ok(());
        }
    };

    interaction
        .create_response(
            bot,
            Response::UpdateMessage(Draft::new().content(ack_text).components(Vec::new())),
        )
        .await?;

    let render_copy = updated.clone();
    let png = tokio::task::spawn_blocking(move || render_board_png(&render_copy)).await??;
    let card = if is_player_resign {
        board_card(&updated, png)
    } else {
        cancelled_card(&updated, png, user_id)
    };
    let finished = is_player_resign.then(|| updated.clone());

    if let Err(err) = card
        .edit(&bot.http, interaction.channel_id, board_msg_id)
        .await
    {
        warn!("couldn't update Connect 4 board after confirmed resign: {err:#}");
    }

    *active.state.lock().unwrap() = updated;
    *active.updated_at.lock().unwrap() = Instant::now();

    if let Some(finished) = finished {
        record_finished(bot, interaction, finished).await;
    }

    Ok(())
}

async fn handle_rematch(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &Arc<ActiveGame>,
    user_id: u64,
) -> Result<()> {
    let fresh = {
        let state = active.state.lock().unwrap();
        if !state.is_finished() {
            Err("Finish or resign the current game first!".to_string())
        } else if state.piece_of_user(user_id).is_none() && !bot.can_admin(interaction.user.id) {
            Err(
                "Only players from this match can start a rematch (or run `/games connect4`)."
                    .to_string(),
            )
        } else {
            let new_id = fastrand::u32(1..=u32::MAX);
            Ok(state.rematch(new_id))
        }
    };

    let mut working = match fresh {
        Ok(s) => s,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction.defer(bot).await?;

    // If Vivy swapped to Red (goes first), play her opening move immediately!
    let (updated, png) =
        tokio::task::spawn_blocking(move || -> anyhow::Result<(GameState, Vec<u8>)> {
            if working.is_ai_turn() {
                working.play_ai_turn();
            }
            let png = render_board_png(&working)?;
            Ok((working, png))
        })
        .await??;

    let card = board_card(&updated, png);
    interaction.edit_response(bot, card).await?;

    let new_active = Arc::new(ActiveGame {
        state: Mutex::new(updated),
        updated_at: Mutex::new(Instant::now()),
        busy: AtomicBool::new(false),
    });
    let mut games = GAMES.lock().unwrap_or_else(|e| e.into_inner());
    prune_stale_games(&mut games, Instant::now());
    // Only replace the channel's slot if another `/games connect4` hasn't superseded `active`.
    if games
        .get(&interaction.channel_id)
        .is_some_and(|cur| !Arc::ptr_eq(cur, active))
    {
        return Ok(());
    }
    games.insert(interaction.channel_id, new_active);

    Ok(())
}

async fn record_finished(bot: &BotCtx, interaction: &ComponentInteraction, state: GameState) {
    let Some(guild) = interaction.guild_id else {
        return;
    };
    let guild_id = guild.get();
    let channel_id = interaction.channel_id.get();
    let summary = format_highlight(&state);
    let saved = bot
        .db
        .call(move |conn| Ok(stats::record(conn, guild_id, channel_id, &state)?))
        .await;
    match saved {
        Ok(true) => {
            if let Some(summary) = summary {
                bot.publish(BotEvent::GameFinished {
                    guild_id: guild,
                    game: "Connect 4",
                    summary,
                });
            }
        }
        Ok(false) => {}
        Err(err) => warn!("failed to save Connect 4 match stats: {err:#}"),
    }
}

fn format_highlight(state: &GameState) -> Option<String> {
    let moves = state.board.move_count();
    let name_of = |piece| match piece {
        Piece::Red => state.red_name.as_str(),
        Piece::Yellow => state.yellow_name.as_str(),
    };
    match state.status {
        GameStatus::Won { winner, .. } => Some(format!(
            "{} beat {} in Connect 4 ({moves} moves)",
            name_of(winner),
            name_of(winner.other()),
        )),
        GameStatus::Draw => Some(format!(
            "{} and {} drew in Connect 4 ({moves} moves)",
            state.red_name, state.yellow_name,
        )),
        GameStatus::Resigned { loser } => Some(format!(
            "{} won Connect 4 after {} resigned ({moves} moves)",
            name_of(loser.other()),
            name_of(loser),
        )),
        GameStatus::Playing => None,
    }
}

async fn tell_ephemeral(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    text: &str,
) -> Result<()> {
    interaction
        .create_response(
            bot,
            Response::Message(
                Draft::new()
                    .content(text)
                    .allowed_mentions(no_pings())
                    .ephemeral(),
            ),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::games::connect4::game::Piece;

    #[test]
    fn reserve_rejects_active_game_and_prunes_stale_finished() {
        let ch_active = ChannelId::new(9_002_001);
        let ch_stale = ChannelId::new(9_002_002);

        let mut finished_state = GameState::new(
            201,
            Some(1),
            "A".into(),
            Some(2),
            "B".into(),
            Difficulty::Easy,
        );
        finished_state.resign(Piece::Red);
        let stale_active = Arc::new(ActiveGame {
            state: Mutex::new(finished_state),
            updated_at: Mutex::new(Instant::now() - FINISHED_GAME_TTL - Duration::from_secs(5)),
            busy: AtomicBool::new(false),
        });
        GAMES.lock().unwrap().insert(ch_stale, stale_active);

        let live_state = GameState::new(
            202,
            Some(1),
            "A".into(),
            Some(2),
            "B".into(),
            Difficulty::Easy,
        );
        let live_active = Arc::new(ActiveGame {
            state: Mutex::new(live_state),
            updated_at: Mutex::new(Instant::now()),
            busy: AtomicBool::new(false),
        });
        let mut guard = reserve_channel_slot(ch_active, live_active, 202).unwrap();
        guard.commit();

        // Stale finished game in ch_stale was pruned during reserve_channel_slot.
        assert!(!GAMES.lock().unwrap().contains_key(&ch_stale));

        // Second game in ch_active must be rejected while unfinished.
        let dup_active = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(
                203,
                Some(3),
                "C".into(),
                Some(4),
                "D".into(),
                Difficulty::Easy,
            )),
            updated_at: Mutex::new(Instant::now()),
            busy: AtomicBool::new(false),
        });
        assert!(reserve_channel_slot(ch_active, dup_active, 203).is_err());

        GAMES.lock().unwrap().remove(&ch_active);
    }

    #[test]
    fn prunes_inactive_unfinished_games_after_24h_while_keeping_recent_ones() {
        let now = Instant::now();
        let ch_abandoned = ChannelId::new(9_002_101);
        let ch_recent = ChannelId::new(9_002_102);

        let abandoned = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(
                210,
                Some(1),
                "A".into(),
                Some(2),
                "B".into(),
                Difficulty::Easy,
            )),
            updated_at: Mutex::new(now - INACTIVE_GAME_TTL - Duration::from_secs(5)),
            busy: AtomicBool::new(false),
        });
        let recent = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(
                211,
                Some(3),
                "C".into(),
                Some(4),
                "D".into(),
                Difficulty::Easy,
            )),
            updated_at: Mutex::new(now - Duration::from_secs(2 * 3600)),
            busy: AtomicBool::new(false),
        });

        let mut map = HashMap::from([(ch_abandoned, abandoned), (ch_recent, recent)]);
        prune_stale_games(&mut map, now);

        assert!(!map.contains_key(&ch_abandoned));
        assert!(map.contains_key(&ch_recent));
    }
}
