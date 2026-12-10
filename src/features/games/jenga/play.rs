//! Running 3D Physics Jenga games: `/games jenga` builds a fresh 12-layer tower,
//! renders a labeled preview PNG via `scripts/mujoco_jenga.py`, and handles row selection,
//! physical block pulls (with MP4 replays), camera rotation, resignation, and rematches.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::user::User;

use super::Settings;
use super::stats;
use super::ui::{
    self, Action, BlockState, GameState, GameStatus, MoveDirection, PullStyle, Slot, collapse_card,
    parse_action, pull_survived_card, rendering_card, resigned_card, tower_card,
};
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{ChannelId, Draft};
use crate::util::mujoco::{MAX_VIDEO_BYTES, Runner, run_script};

const JENGA_SCRIPT: &str = "scripts/mujoco_jenga.py";

struct ActiveGame {
    state: Mutex<GameState>,
    preview_png: Mutex<Vec<u8>>,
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

    // Reject starting a second active game in the same channel (finished games can be replaced).
    {
        let games = GAMES.lock().unwrap();
        if let Some(existing) = games.get(&channel)
            && !existing.state.lock().unwrap().is_finished()
        {
            return Err(user_error(
                "A Jenga tower is already standing in this channel. Finish or resign it first!",
            ));
        }
    }

    ctx.defer().await?;

    let settings = Settings::default();
    let runner = build_runner(&settings);
    let game_id = fastrand::u32(..);
    let mut state = GameState::new(game_id, player1.get(), opponent);

    let (blocks, preview_png) =
        render_preview(&runner, None, state.angle_deg(), Some(state.selected_row))
            .await
            .context("rendering initial Jenga tower")?;
    state.blocks = blocks;

    let card = tower_card(&state, preview_png.clone());
    let active = Arc::new(ActiveGame {
        state: Mutex::new(state),
        preview_png: Mutex::new(preview_png),
        busy: AtomicBool::new(false),
    });

    GAMES.lock().unwrap().insert(channel, active);
    ctx.send(card).await?;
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
    let is_admin = bot.is_admin(user_id);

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
        Action::Pull(slot) => handle_pull(bot, interaction, &active, user_id.get(), slot).await,
        Action::NextTurn => handle_next_turn(bot, interaction, &active, user_id.get()).await,
        Action::Resign => handle_resign(bot, interaction, &active, user_id.get(), is_admin).await,
        Action::NewTower => handle_new_tower(bot, interaction, &active, user_id.get()).await,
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
            let preview_png = active.preview_png.lock().unwrap().clone();
            Ok(tower_card(&state, preview_png))
        }
    };
    let card = match updated {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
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
            let preview_png = active.preview_png.lock().unwrap().clone();
            Ok(tower_card(&state, preview_png))
        }
    };
    let card = match updated {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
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
        if state.status != GameStatus::Playing {
            Err("That tower isn't ready for a move right now.".to_string())
        } else if state.current_player() != user_id {
            Err(format!("It's <@{}>'s turn!", state.current_player()))
        } else if !state.select_row(row) {
            Err("Top 2 rows (11–12) are locked!".to_string())
        } else {
            let loading = rendering_card(&state, &format!("Highlighting Row {row}…"));
            Ok((
                state.blocks.clone(),
                state.angle_deg(),
                state.selected_row,
                loading,
            ))
        }
    };
    let (blocks, angle_deg, selected_row, loading_card) = match selection {
        Ok(data) => data,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(loading_card))
        .await?;
    let runner = build_runner(&Settings::default());
    let (_, preview_png) =
        render_preview(&runner, Some(&blocks), angle_deg, Some(selected_row)).await?;

    *active.preview_png.lock().unwrap() = preview_png.clone();
    let card = {
        let state = active.state.lock().unwrap();
        tower_card(&state, preview_png)
    };
    interaction.edit_response(bot, card).await?;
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
        if state.status != GameStatus::Playing {
            Err("That tower isn't ready to rotate right now.".to_string())
        } else if !state.is_player(user_id) {
            Err("Only players in this game can rotate the camera.".to_string())
        } else {
            state.rotate();
            let angle = state.angle_deg();
            let loading = rendering_card(&state, &format!("Rotating view to {}°…", angle as i32));
            Ok((state.blocks.clone(), angle, state.selected_row, loading))
        }
    };
    let (blocks, angle_deg, selected_row, loading_card) = match rotated {
        Ok(data) => data,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(loading_card))
        .await?;
    let runner = build_runner(&Settings::default());
    let (_, preview_png) =
        render_preview(&runner, Some(&blocks), angle_deg, Some(selected_row)).await?;

    *active.preview_png.lock().unwrap() = preview_png.clone();
    let card = {
        let state = active.state.lock().unwrap();
        tower_card(&state, preview_png)
    };
    interaction.edit_response(bot, card).await?;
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
    let runner = build_runner(&Settings::default());
    let pull = match render_pull(
        &runner,
        &blocks,
        row,
        slot,
        angle_deg,
        row,
        pull_style,
        move_direction,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            warn!("Jenga pull simulation failed: {err:#}");
            // Restore the previous tower card so the game isn't left on the temporary loading view.
            let prev_png = active.preview_png.lock().unwrap().clone();
            let restored = {
                let state = active.state.lock().unwrap();
                tower_card(&state, prev_png)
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

    *active.preview_png.lock().unwrap() = pull.preview_png;

    let (card, finished) = {
        let mut state = active.state.lock().unwrap();
        state.apply_pull_result(
            user_id,
            row,
            slot,
            pull.blocks,
            pull.collapsed,
            pull.fell_count,
        );
        match state.status {
            GameStatus::Collapsed {
                loser,
                winner,
                fell_count,
                row,
                slot,
            } => (
                collapse_card(&state, loser, winner, fell_count, row, slot, pull.video_mp4),
                Some(state.clone()),
            ),
            _ => (
                pull_survived_card(&state, user_id, row, slot, pull.video_mp4),
                None,
            ),
        }
    };

    if let Some(finished_state) = finished {
        record_finished(bot, interaction, finished_state).await;
    }

    interaction.edit_response(bot, card).await?;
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
        } else if !state.is_player(user_id) {
            Err("Only players in this game can advance turns.".to_string())
        } else {
            state.begin_next_turn();
            let preview_png = active.preview_png.lock().unwrap().clone();
            Ok(tower_card(&state, preview_png))
        }
    };
    let card = match next {
        Ok(card) => card,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    Ok(())
}

async fn handle_resign(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
    is_admin: bool,
) -> Result<()> {
    let resigned = {
        let mut state = active.state.lock().unwrap();
        if state.is_finished() {
            Err("This Jenga game has already ended.".to_string())
        } else if !state.is_player(user_id) && !is_admin {
            Err("Only players in this game can resign.".to_string())
        } else {
            let loser = if state.is_player(user_id) {
                user_id
            } else {
                state.current_player()
            };
            state.resign(loser);
            let winner = state.opponent_of(loser);
            Ok((resigned_card(&state, loser, winner), state.clone()))
        }
    };
    let (card, finished_state) = match resigned {
        Ok(data) => data,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    record_finished(bot, interaction, finished_state).await;

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    Ok(())
}

async fn handle_new_tower(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let check = {
        let state = active.state.lock().unwrap();
        if !state.is_finished() {
            Err("This tower is still standing!".to_string())
        } else if !state.is_player(user_id) {
            Err(
                "Only players from this match can start a rematch here (or run `/games jenga`)."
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
    let runner = build_runner(&Settings::default());
    let new_game_id = fastrand::u32(..);
    let (blocks, preview_png) =
        render_preview(&runner, None, ui::CAMERA_ANGLES[0], Some(5)).await?;

    *active.preview_png.lock().unwrap() = preview_png.clone();
    let card = {
        let mut state = active.state.lock().unwrap();
        state.reset_for_rematch(new_game_id, blocks);
        tower_card(&state, preview_png)
    };

    interaction.edit_response(bot, card).await?;
    Ok(())
}

struct RenderedPull {
    collapsed: bool,
    fell_count: usize,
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
    if video_mp4.len() > MAX_VIDEO_BYTES {
        bail!(
            "rendered Jenga video ({:.1} MB) exceeds Discord's 10 MB upload limit",
            video_mp4.len() as f64 / (1024.0 * 1024.0)
        );
    }

    let preview_png = tokio::fs::read(&output.preview_png)
        .await
        .context("reading post-pull Jenga preview PNG")?;

    Ok(RenderedPull {
        collapsed: output.collapsed,
        fell_count: output.fell_count,
        blocks: output.blocks,
        video_mp4,
        preview_png,
    })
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
    if let Err(err) = bot
        .db
        .call(move |conn| Ok(stats::record(conn, guild_id, channel_id, &state)?))
        .await
    {
        warn!("failed to save Jenga match stats: {err:#}");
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
            Response::Message(Draft::new().content(text).ephemeral()),
        )
        .await
}
