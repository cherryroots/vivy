//! Running 3D Physics Jenga games: `/games jenga` builds a fresh 12-layer tower,
//! renders a labeled preview PNG via `scripts/mujoco_jenga.py`, and handles row selection,
//! physical block pulls (with MP4 replays), camera rotation, resignation, and rematches.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::user::User;

use super::Settings;
use super::stats;
use super::ui::{
    self, Action, BlockState, GameState, GameStatus, MoveDirection, PullStyle, Slot,
    cancelled_card, collapse_card, finished_recovery_card, parse_action, pull_survived_card,
    rendering_card, resign_confirm_card, resigned_card, tower_card, updating_tower_card,
};
use crate::core::events::BotEvent;
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{ChannelId, Draft, MessageId, no_pings};
use crate::util::mujoco::{Runner, run_script};

const JENGA_SCRIPT: &str = "scripts/mujoco_jenga.py";
const FINISHED_GAME_TTL: Duration = Duration::from_secs(60 * 60);
const INACTIVE_GAME_TTL: Duration = Duration::from_secs(24 * 60 * 60);

struct ActiveGame {
    state: Mutex<GameState>,
    preview_png: Mutex<Arc<Vec<u8>>>,
    updated_at: Mutex<Instant>,
    busy: AtomicBool,
}

/// Active Jenga games by channel (one tower per channel at a time).
static GAMES: LazyLock<Mutex<HashMap<ChannelId, Arc<ActiveGame>>>> = LazyLock::new(Mutex::default);

/// Clears `ActiveGame::busy` automatically when dropped, even on early return or error.
struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Removes a reserved channel slot from `GAMES` if game creation fails before the card is posted.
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
            "A Jenga tower is already standing in this channel. Finish or resign it first!",
        );
    }
    games.insert(channel, active);
    Ok(ChannelSlotGuard {
        channel,
        game_id,
        committed: false,
    })
}

#[derive(Deserialize)]
struct PreviewOutput {
    ok: bool,
    blocks: Vec<BlockState>,
    preview_png: String,
}

#[derive(Deserialize)]
struct PullOutput {
    ok: bool,
    collapsed: bool,
    fell_count: usize,
    #[serde(default)]
    pub jammed: bool,
    blocks: Vec<BlockState>,
    video_path: String,
    preview_png: String,
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "jenga",
    desc = "3D real-physics Jenga tower (solo practice or 1v1 duel)"
)]
pub struct Jenga {
    /// Optional opponent for a 2-player turn-based duel
    pub opponent: Option<User>,
}

/// `/games jenga`
pub async fn jenga(ctx: &CommandCtx, args: Jenga) -> Result<()> {
    let channel = ctx.channel_id();
    let player1 = ctx.author_id();
    let opponent = match args.opponent {
        Some(opp) => {
            if opp.id == player1 {
                return Err(user_error(
                    "Leave `opponent` blank for solo practice instead of challenging yourself!",
                ));
            }
            if opp.bot {
                return Err(user_error(
                    "Bots can't pull Jenga blocks — challenge a person or play solo!",
                ));
            }
            Some(opp.id.get())
        }
        None => None,
    };

    let game_id = fastrand::u32(..);
    let initial_state = GameState::new(game_id, player1.get(), opponent);
    let angle_deg = initial_state.angle_deg();
    let selected_row = initial_state.selected_row;
    let active = Arc::new(ActiveGame {
        state: Mutex::new(initial_state),
        preview_png: Mutex::new(Arc::new(Vec::new())),
        updated_at: Mutex::new(Instant::now()),
        busy: AtomicBool::new(true),
    });

    // Reserve the channel slot before deferring/rendering so concurrent `/games jenga`
    // invocations cannot spawn duplicate towers. Rolled back automatically on any error.
    let mut slot_guard =
        reserve_channel_slot(channel, Arc::clone(&active), game_id).map_err(user_error)?;
    let _busy_guard = BusyGuard(&active.busy);

    ctx.defer().await?;

    let settings = jenga_settings(&ctx.bot);
    let runner = build_runner(&settings);

    let (blocks, preview_png) = render_preview(&runner, None, angle_deg, Some(selected_row))
        .await
        .context("rendering initial Jenga tower")?;

    let preview_png = Arc::new(preview_png);
    let card = {
        let mut state = active.state.lock().unwrap();
        state.blocks = blocks;
        tower_card(&state, preview_png.as_slice())
    };
    *active.preview_png.lock().unwrap() = preview_png;
    *active.updated_at.lock().unwrap() = Instant::now();

    ctx.send(card).await?;
    slot_guard.commit();
    info!("Started 3D Jenga game {game_id} in channel {channel}");
    Ok(())
}

/// Handles row selection, block pulls, camera rotation, Next Turn, Resign, and New Tower.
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
        return tell_ephemeral(bot, interaction, "This Jenga game is no longer active.").await;
    };

    let user_id = interaction.user.id;
    let is_admin = bot.can_admin(user_id);

    // 2-step resign cancel doesn't touch the active game state or lock.
    if action == Action::CancelResign {
        interaction
            .create_response(
                bot,
                Response::UpdateMessage(
                    Draft::new()
                        .content("Resign cancelled — the tower stands!")
                        .components(Vec::new()),
                ),
            )
            .await?;
        return Ok(());
    }

    // First click on Resign opens an ephemeral confirmation without locking the tower.
    if action == Action::Resign {
        let check = {
            let state = active.state.lock().unwrap();
            let is_player = state.is_player(user_id.get());
            if state.is_finished() {
                Err("This Jenga game has already ended.".to_string())
            } else if !is_player && !is_admin {
                Err("Only players in this game can resign.".to_string())
            } else {
                Ok(!is_player)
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

    // Serialize all actions that mutate state or invoke MuJoCo.
    if active.busy.swap(true, Ordering::AcqRel) {
        return tell_ephemeral(bot, interaction, "Hold steady — the tower is still moving!").await;
    }
    let _guard = BusyGuard(&active.busy);

    match action {
        Action::SelectRow => handle_select_row(bot, interaction, &active, user_id.get()).await,
        Action::ToggleStyle => handle_toggle_style(bot, interaction, &active, user_id.get()).await,
        Action::ToggleDirection => {
            handle_toggle_direction(bot, interaction, &active, user_id.get()).await
        }
        Action::Rotate => handle_rotate(bot, interaction, &active, user_id.get()).await,
        Action::Join => handle_join(bot, interaction, &active, user_id.get()).await,
        Action::Pull(slot) => handle_pull(bot, interaction, &active, user_id.get(), slot).await,
        Action::NextTurn => handle_next_turn(bot, interaction, &active, user_id.get()).await,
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
        Action::NewTower => {
            handle_new_tower(bot, interaction, &active, user_id.get(), is_admin).await
        }
        Action::Resign | Action::CancelResign => unreachable!(),
    }
}

async fn handle_toggle_style(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let updated = {
        let mut state = active.state.lock().unwrap();
        if state.status != GameStatus::Playing {
            Err("That tower isn't ready for a move right now.".to_string())
        } else if state.current_player() != user_id {
            Err(format!("It's <@{}>'s turn!", state.current_player()))
        } else {
            state.toggle_pull_style();
            let preview_png = Arc::clone(&active.preview_png.lock().unwrap());
            Ok(tower_card(&state, preview_png.as_slice()))
        }
    };
    let card = match updated {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_toggle_direction(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let updated = {
        let mut state = active.state.lock().unwrap();
        if state.status != GameStatus::Playing {
            Err("That tower isn't ready for a move right now.".to_string())
        } else if state.current_player() != user_id {
            Err(format!("It's <@{}>'s turn!", state.current_player()))
        } else {
            state.toggle_move_direction();
            let preview_png = Arc::clone(&active.preview_png.lock().unwrap());
            Ok(tower_card(&state, preview_png.as_slice()))
        }
    };
    let card = match updated {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_select_row(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let Some(row) = interaction
        .values
        .first()
        .and_then(|v| v.parse::<u8>().ok())
    else {
        return tell_ephemeral(bot, interaction, "Pick a valid row from the menu.").await;
    };

    let selection = {
        let mut state = active.state.lock().unwrap();
        let prev_row = state.selected_row;
        if state.status != GameStatus::Playing {
            Err("That tower isn't ready for a move right now.".to_string())
        } else if state.current_player() != user_id {
            Err(format!("It's <@{}>'s turn!", state.current_player()))
        } else if !state.select_row(row) {
            Err("Top 2 rows (11–12) are locked!".to_string())
        } else {
            let loading = updating_tower_card(&state, &format!("Highlighting Row {row}…"));
            Ok((
                prev_row,
                state.blocks.clone(),
                state.angle_deg(),
                state.selected_row,
                loading,
            ))
        }
    };
    let (prev_row, blocks, angle_deg, selected_row, loading_card) = match selection {
        Ok(data) => data,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(loading_card))
        .await?;
    let runner = build_runner(&jenga_settings(bot));
    let (_, preview_png) =
        match render_preview(&runner, Some(&blocks), angle_deg, Some(selected_row)).await {
            Ok(res) => res,
            Err(err) => {
                warn!("Jenga row-select preview failed: {err:#}");
                let prev_png = Arc::clone(&active.preview_png.lock().unwrap());
                let restored = {
                    let mut state = active.state.lock().unwrap();
                    state.selected_row = prev_row;
                    tower_card(&state, prev_png.as_slice())
                };
                let _ = interaction.edit_response(bot, restored).await;
                interaction
                    .create_followup(
                        bot,
                        Draft::new()
                            .content(format!("⚠️ Couldn't highlight that row: {err}"))
                            .ephemeral(),
                    )
                    .await?;
                return Ok(());
            }
        };

    let preview_png = Arc::new(preview_png);
    *active.preview_png.lock().unwrap() = Arc::clone(&preview_png);
    let card = {
        let state = active.state.lock().unwrap();
        tower_card(&state, preview_png.as_slice())
    };
    interaction.edit_response(bot, card).await?;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_rotate(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let rotated = {
        let mut state = active.state.lock().unwrap();
        let prev_angle = state.angle_index;
        if state.status != GameStatus::Playing {
            Err("That tower isn't ready to rotate right now.".to_string())
        } else if state.current_player() != user_id {
            Err(format!(
                "It's <@{}>'s turn to rotate the camera!",
                state.current_player()
            ))
        } else {
            state.rotate();
            let angle = state.angle_deg();
            let loading =
                updating_tower_card(&state, &format!("Rotating view to {}°…", angle as i32));
            Ok((
                prev_angle,
                state.blocks.clone(),
                angle,
                state.selected_row,
                loading,
            ))
        }
    };
    let (prev_angle, blocks, angle_deg, selected_row, loading_card) = match rotated {
        Ok(data) => data,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(loading_card))
        .await?;
    let runner = build_runner(&jenga_settings(bot));
    let (_, preview_png) =
        match render_preview(&runner, Some(&blocks), angle_deg, Some(selected_row)).await {
            Ok(res) => res,
            Err(err) => {
                warn!("Jenga camera rotate preview failed: {err:#}");
                let prev_png = Arc::clone(&active.preview_png.lock().unwrap());
                let restored = {
                    let mut state = active.state.lock().unwrap();
                    state.angle_index = prev_angle;
                    tower_card(&state, prev_png.as_slice())
                };
                let _ = interaction.edit_response(bot, restored).await;
                interaction
                    .create_followup(
                        bot,
                        Draft::new()
                            .content(format!("⚠️ Couldn't rotate the camera: {err}"))
                            .ephemeral(),
                    )
                    .await?;
                return Ok(());
            }
        };

    let preview_png = Arc::new(preview_png);
    *active.preview_png.lock().unwrap() = Arc::clone(&preview_png);
    let card = {
        let state = active.state.lock().unwrap();
        tower_card(&state, preview_png.as_slice())
    };
    interaction.edit_response(bot, card).await?;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_pull(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
    slot: Slot,
) -> Result<()> {
    let pull_target = {
        let state = active.state.lock().unwrap();
        if state.status != GameStatus::Playing {
            Err("Wait for the next turn before pulling.".to_string())
        } else if state.current_player() != user_id {
            Err(format!("It's <@{}>'s turn!", state.current_player()))
        } else if !state.is_valid_pull(state.selected_row, slot) {
            Err(format!(
                "Row {} {} is already empty!",
                state.selected_row,
                slot.label()
            ))
        } else {
            let verb = match (state.move_direction, state.pull_style) {
                (MoveDirection::Pull, PullStyle::Steady) => "is pulling",
                (MoveDirection::Pull, PullStyle::Tug) => "is yanking ⚡",
                (MoveDirection::Push, PullStyle::Steady) => "is pushing",
                (MoveDirection::Push, PullStyle::Tug) => "is shoving ⚡",
            };
            let loading = rendering_card(
                &state,
                &format!(
                    "<@{user_id}> {verb} Row {} · {}…",
                    state.selected_row,
                    slot.label()
                ),
            );
            Ok((
                state.blocks.clone(),
                state.selected_row,
                state.angle_deg(),
                state.pull_style,
                state.move_direction,
                loading,
            ))
        }
    };
    let (blocks, row, angle_deg, pull_style, move_direction, loading_card) = match pull_target {
        Ok(data) => data,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(loading_card))
        .await?;
    let runner = build_runner(&jenga_settings(bot));
    let max_video_bytes = bot.upload_limit(interaction.guild_id);
    let pull = match render_pull(
        &runner,
        &blocks,
        row,
        slot,
        angle_deg,
        row,
        pull_style,
        move_direction,
        max_video_bytes,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            warn!("Jenga pull simulation failed: {err:#}");
            // Restore the previous tower card so the game isn't left on the temporary loading view.
            let prev_png = Arc::clone(&active.preview_png.lock().unwrap());
            let restored = {
                let state = active.state.lock().unwrap();
                tower_card(&state, prev_png.as_slice())
            };
            let _ = interaction.edit_response(bot, restored).await;
            interaction
                .create_followup(
                    bot,
                    Draft::new()
                        .content(format!("⚠️ Couldn't simulate that pull: {err}"))
                        .ephemeral(),
                )
                .await?;
            return Ok(());
        }
    };

    // Apply the pull on a cloned state first and deliver the Discord update BEFORE mutating
    // live state or writing stats, so a transient upload failure never orphans the tower.
    let (next_state, card, finished) = {
        let mut cloned = active
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (card, finished) = if pull.jammed {
            cloned.apply_jammed_pull(pull.blocks);
            (
                ui::pull_jammed_card(&cloned, user_id, row, slot, pull.video_mp4),
                None,
            )
        } else {
            cloned.apply_pull_result(
                user_id,
                row,
                slot,
                pull.blocks,
                pull.collapsed,
                pull.fell_count,
            );
            match cloned.status {
                GameStatus::Collapsed {
                    loser,
                    winner,
                    fell_count,
                    row,
                    slot,
                } => (
                    collapse_card(
                        &cloned,
                        loser,
                        winner,
                        fell_count,
                        row,
                        slot,
                        pull.video_mp4,
                    ),
                    Some(cloned.clone()),
                ),
                _ => (
                    pull_survived_card(&cloned, user_id, row, slot, pull.video_mp4),
                    None,
                ),
            }
        };
        (cloned, card, finished)
    };

    if let Err(err) = interaction.edit_response(bot, card).await {
        warn!("Jenga pull Discord edit_response failed: {err:#}");
        let restored = {
            let state = active.state.lock().unwrap_or_else(|e| e.into_inner());
            let png = Arc::clone(&active.preview_png.lock().unwrap_or_else(|e| e.into_inner()));
            tower_card(&state, png.as_slice())
        };
        let _ = interaction.edit_response(bot, restored).await;
        return Err(err);
    }

    *active.preview_png.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(pull.preview_png);
    *active.state.lock().unwrap_or_else(|e| e.into_inner()) = next_state;
    *active.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();

    if let Some(finished_state) = finished {
        record_finished(bot, interaction, finished_state).await;
    }
    Ok(())
}

async fn handle_join(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let joined = {
        let mut state = active.state.lock().unwrap();
        if state.is_finished() {
            Err("This Jenga game has already ended.".to_string())
        } else if !state.is_solo() {
            Err("This tower already has two players.".to_string())
        } else if state.is_player(user_id) {
            Err("You're already Player 1! Wait for someone else to join.".to_string())
        } else if state.join_as_player2(user_id) {
            let preview_png = Arc::clone(&active.preview_png.lock().unwrap());
            Ok(tower_card(&state, preview_png.as_slice()))
        } else {
            Err("Couldn't join this Jenga tower right now.".to_string())
        }
    };
    let card = match joined {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    *active.updated_at.lock().unwrap() = Instant::now();
    Ok(())
}

async fn handle_next_turn(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let next = {
        let mut state = active.state.lock().unwrap();
        if !matches!(state.status, GameStatus::ShowingPull { .. }) {
            Err("Already showing the tower preview.".to_string())
        } else if state.current_player() != user_id {
            Err(format!(
                "Waiting for <@{}> to start the next turn!",
                state.current_player()
            ))
        } else {
            state.begin_next_turn();
            let preview_png = Arc::clone(&active.preview_png.lock().unwrap());
            Ok(tower_card(&state, preview_png.as_slice()))
        }
    };
    let card = match next {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    *active.updated_at.lock().unwrap() = Instant::now();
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
    let resigned = {
        let mut state = active.state.lock().unwrap();
        let is_player = state.is_player(user_id);
        if state.is_finished() {
            Err("This Jenga game has already ended.".to_string())
        } else if !is_player && !is_admin {
            Err("Only players in this game can resign.".to_string())
        } else if is_player {
            state.resign(user_id);
            let winner = state.opponent_of(user_id);
            Ok((
                resigned_card(&state, user_id, winner),
                Some(state.clone()),
                "🏳️ You resigned the Jenga game.",
            ))
        } else {
            // Non-player admin cancels/voids the match without recording a win or loss.
            let loser = state.current_player();
            state.resign(loser);
            Ok((
                cancelled_card(&state, user_id),
                None,
                "🛑 Jenga game cancelled.",
            ))
        }
    };
    let (card, finished_state, ack_text) = match resigned {
        Ok(data) => data,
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

    if let Err(err) = card
        .edit(&bot.http, interaction.channel_id, board_msg_id)
        .await
    {
        warn!("couldn't update Jenga board after confirmed resign: {err:#}");
    }

    *active.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();

    if let Some(finished) = finished_state {
        record_finished(bot, interaction, finished).await;
    }

    Ok(())
}

async fn handle_new_tower(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &Arc<ActiveGame>,
    user_id: u64,
    is_admin: bool,
) -> Result<()> {
    let check = {
        let state = active.state.lock().unwrap();
        if !state.is_finished() {
            Err("This tower is still standing!".to_string())
        } else if !state.is_player(user_id) && !is_admin {
            Err(
                "Only players from this match or an admin can start a rematch here (or run `/games jenga`)."
                    .to_string(),
            )
        } else {
            Ok(rendering_card(&state, "Building a fresh 12-layer tower…"))
        }
    };
    let loading_card = match check {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(loading_card))
        .await?;
    let runner = build_runner(&jenga_settings(bot));
    let new_game_id = fastrand::u32(..);
    let (blocks, preview_png) =
        match render_preview(&runner, None, ui::CAMERA_ANGLES[0], Some(5)).await {
            Ok(res) => res,
            Err(err) => {
                warn!("Jenga new tower preview failed: {err:#}");
                let restored = {
                    let state = active.state.lock().unwrap();
                    finished_recovery_card(&state)
                };
                let _ = interaction.edit_response(bot, restored).await;
                interaction
                    .create_followup(
                        bot,
                        Draft::new()
                            .content(format!("⚠️ Couldn't build a new tower: {err}"))
                            .ephemeral(),
                    )
                    .await?;
                return Ok(());
            }
        };

    // Ensure no concurrent `/games jenga` superseded `active` while rendering.
    let still_current = GAMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&interaction.channel_id)
        .is_some_and(|cur| Arc::ptr_eq(cur, active));
    if !still_current {
        return Ok(());
    }

    let preview_png = Arc::new(preview_png);
    let (next_state, card) = {
        let mut cloned = active
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        cloned.reset_for_rematch(new_game_id, blocks);
        let card = tower_card(&cloned, preview_png.as_slice());
        (cloned, card)
    };

    interaction.edit_response(bot, card).await?;
    *active.preview_png.lock().unwrap_or_else(|e| e.into_inner()) = preview_png;
    *active.state.lock().unwrap_or_else(|e| e.into_inner()) = next_state;
    *active.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    Ok(())
}

struct RenderedPull {
    collapsed: bool,
    fell_count: usize,
    pub jammed: bool,
    blocks: Vec<BlockState>,
    video_mp4: Vec<u8>,
    preview_png: Vec<u8>,
}

async fn render_preview(
    runner: &Runner,
    blocks: Option<&[BlockState]>,
    angle_deg: f64,
    selected_row: Option<u8>,
) -> anyhow::Result<(Vec<BlockState>, Vec<u8>)> {
    let dir = tempfile::tempdir().context("creating temporary folder for Jenga preview")?;
    let preview_path = dir.path().join("preview.png");

    let payload = json!({
        "mode": "preview",
        "blocks": blocks,
        "angle_deg": angle_deg,
        "selected_row": selected_row,
        "preview_png": preview_path.to_string_lossy(),
    });

    let raw = run_script(runner, JENGA_SCRIPT, &payload).await?;
    let output: PreviewOutput =
        serde_json::from_value(raw).context("parsing Jenga preview JSON")?;
    if !output.ok {
        bail!("Jenga preview script reported failure");
    }

    let png = tokio::fs::read(&output.preview_png)
        .await
        .context("reading Jenga preview PNG")?;
    if png.is_empty() {
        bail!("rendered Jenga preview PNG is empty");
    }
    Ok((output.blocks, png))
}

#[allow(clippy::too_many_arguments)]
async fn render_pull(
    runner: &Runner,
    blocks: &[BlockState],
    row: u8,
    slot: Slot,
    angle_deg: f64,
    selected_row: u8,
    pull_style: PullStyle,
    move_direction: MoveDirection,
    max_video_bytes: usize,
) -> anyhow::Result<RenderedPull> {
    let dir = tempfile::tempdir().context("creating temporary folder for Jenga pull")?;
    let mp4_path = dir.path().join("move.mp4");
    let preview_path = dir.path().join("after.png");

    let payload = json!({
        "mode": "pull",
        "blocks": blocks,
        "target": { "row": row, "slot": slot.index() },
        "angle_deg": angle_deg,
        "selected_row": selected_row,
        "pull_style": pull_style.as_str(),
        "direction": move_direction.as_str(),
        "output_mp4": mp4_path.to_string_lossy(),
        "preview_png": preview_path.to_string_lossy(),
    });

    let raw = run_script(runner, JENGA_SCRIPT, &payload).await?;
    let output: PullOutput = serde_json::from_value(raw).context("parsing Jenga pull JSON")?;
    if !output.ok {
        bail!("Jenga pull script reported failure");
    }

    let video_mp4 = tokio::fs::read(&output.video_path)
        .await
        .context("reading Jenga pull MP4")?;
    if video_mp4.is_empty() {
        bail!("rendered Jenga MP4 is empty");
    }
    if video_mp4.len() > max_video_bytes {
        bail!(
            "rendered Jenga video ({:.1} MB) exceeds Discord's {:.0} MB upload limit",
            video_mp4.len() as f64 / (1024.0 * 1024.0),
            max_video_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    let preview_png = tokio::fs::read(&output.preview_png)
        .await
        .context("reading post-pull Jenga preview PNG")?;

    Ok(RenderedPull {
        collapsed: output.collapsed,
        fell_count: output.fell_count,
        jammed: output.jammed,
        blocks: output.blocks,
        video_mp4,
        preview_png,
    })
}

fn jenga_settings(bot: &BotCtx) -> Settings {
    match bot
        .config
        .feature::<crate::features::games::Settings>("games")
    {
        Ok(games) => games.jenga,
        Err(err) => {
            warn!("failed to read [features.games.jenga] settings, using defaults: {err:#}");
            Settings::default()
        }
    }
}

fn build_runner(settings: &Settings) -> Runner {
    Runner::from_config(settings.python.as_deref(), settings.timeout_secs)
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
                    game: "Jenga",
                    summary,
                });
            }
        }
        Ok(false) => {}
        Err(err) => warn!("failed to save Jenga match stats: {err:#}"),
    }
}

fn format_highlight(state: &GameState) -> Option<String> {
    match state.status {
        GameStatus::Collapsed {
            loser,
            winner: Some(winner),
            fell_count,
            ..
        } => Some(format!(
            "<@{winner}> beat <@{loser}> in Jenga after {} pulls ({fell_count} blocks fell)",
            state.pulls_completed
        )),
        GameStatus::Collapsed {
            loser,
            winner: None,
            fell_count,
            ..
        } => Some(format!(
            "<@{loser}> survived {} solo Jenga pulls before toppling {fell_count} blocks",
            state.pulls_completed
        )),
        GameStatus::Resigned {
            loser,
            winner: Some(winner),
        } => Some(format!(
            "<@{winner}> won a Jenga duel after <@{loser}> resigned ({} pulls)",
            state.pulls_completed
        )),
        GameStatus::Resigned {
            loser,
            winner: None,
        } => Some(format!(
            "<@{loser}> finished a solo Jenga tower after {} pulls",
            state.pulls_completed
        )),
        GameStatus::Playing | GameStatus::ShowingPull { .. } => None,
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

    #[test]
    fn channel_slot_guard_blocks_duplicates_and_releases_on_drop() {
        let channel = ChannelId::new(9_001_001);
        let active1 = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(101, 1, None)),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(Instant::now()),
            busy: AtomicBool::new(true),
        });
        let guard1 = reserve_channel_slot(channel, Arc::clone(&active1), 101).unwrap();

        // A second attempt while the first is reserved/active must be rejected.
        let active2 = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(102, 2, None)),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(Instant::now()),
            busy: AtomicBool::new(true),
        });
        assert!(reserve_channel_slot(channel, active2, 102).is_err());

        // Dropping the uncommitted guard releases the channel slot cleanly.
        drop(guard1);
        let active3 = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(103, 3, None)),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(Instant::now()),
            busy: AtomicBool::new(false),
        });
        let mut guard3 = reserve_channel_slot(channel, active3, 103).unwrap();
        guard3.commit();
        drop(guard3);
        assert!(GAMES.lock().unwrap().contains_key(&channel));
        GAMES.lock().unwrap().remove(&channel);
    }

    #[test]
    fn prunes_inactive_unfinished_and_stale_finished_games() {
        let now = Instant::now();
        let ch_abandoned = ChannelId::new(9_001_101);
        let ch_recent = ChannelId::new(9_001_102);
        let ch_finished = ChannelId::new(9_001_103);
        let ch_busy_old = ChannelId::new(9_001_104);

        let abandoned = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(110, 1, None)),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(now - INACTIVE_GAME_TTL - Duration::from_secs(5)),
            busy: AtomicBool::new(false),
        });
        let recent = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(111, 2, None)),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(now - Duration::from_secs(2 * 3600)),
            busy: AtomicBool::new(false),
        });
        let mut finished_state = GameState::new(112, 3, None);
        finished_state.resign(3);
        let finished = Arc::new(ActiveGame {
            state: Mutex::new(finished_state),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(now - FINISHED_GAME_TTL - Duration::from_secs(5)),
            busy: AtomicBool::new(false),
        });
        let busy_old = Arc::new(ActiveGame {
            state: Mutex::new(GameState::new(113, 4, None)),
            preview_png: Mutex::new(Arc::new(Vec::new())),
            updated_at: Mutex::new(now - INACTIVE_GAME_TTL - Duration::from_secs(5)),
            busy: AtomicBool::new(true),
        });

        let mut map = HashMap::from([
            (ch_abandoned, abandoned),
            (ch_recent, recent),
            (ch_finished, finished),
            (ch_busy_old, busy_old),
        ]);
        prune_stale_games(&mut map, now);

        assert!(!map.contains_key(&ch_abandoned));
        assert!(map.contains_key(&ch_recent));
        assert!(!map.contains_key(&ch_finished));
        assert!(map.contains_key(&ch_busy_old));
    }

    #[test]
    fn pull_output_deserializes_jammed_with_backward_compatible_default() {
        let legacy_json = json!({
            "ok": true,
            "collapsed": false,
            "fell_count": 0,
            "blocks": [],
            "video_path": "/tmp/move.mp4",
            "preview_png": "/tmp/after.png"
        });
        let legacy: PullOutput = serde_json::from_value(legacy_json).unwrap();
        assert!(!legacy.jammed);

        let jammed_json = json!({
            "ok": true,
            "collapsed": false,
            "fell_count": 0,
            "jammed": true,
            "blocks": [],
            "video_path": "/tmp/move.mp4",
            "preview_png": "/tmp/after.png"
        });
        let jammed: PullOutput = serde_json::from_value(jammed_json).unwrap();
        assert!(jammed.jammed);
    }
}
