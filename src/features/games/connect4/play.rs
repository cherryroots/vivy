//! Running Connect 4 matches: `/games connect4` starts a solo vs Vivy or 1v1 PvP match,
//! renders a crisp SVG→PNG board in ~15ms, and updates live on button presses.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::user::User;

use super::game::{Difficulty, GameState, GameStatus};
use super::render::render_board_png;
use super::stats;
use super::ui::{Action, board_card, parse_action};
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{ChannelId, Draft, no_pings};

struct ActiveGame {
    state: Mutex<GameState>,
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

    let render_state = state.clone();
    let png = tokio::task::spawn_blocking(move || render_board_png(&render_state)).await??;
    let card = board_card(&state, png);

    let active = Arc::new(ActiveGame {
        state: Mutex::new(state),
        busy: AtomicBool::new(false),
    });
    GAMES.lock().unwrap().insert(channel, active);

    ctx.send(card).await?;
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
    let is_admin = bot.is_admin(user_id);

    if active.busy.swap(true, Ordering::AcqRel) {
        return tell_ephemeral(bot, interaction, "Hang on — processing the last move!").await;
    }
    let _guard = BusyGuard(&active.busy);

    match action {
        Action::Drop(col) => handle_drop(bot, interaction, &active, user_id.get(), col).await,
        Action::Resign => handle_resign(bot, interaction, &active, user_id.get(), is_admin).await,
        Action::Rematch => handle_rematch(bot, interaction, &active, user_id.get()).await,
    }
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
    *active.state.lock().unwrap() = updated;

    if let Some(finished_state) = finished {
        record_finished(bot, interaction, finished_state).await;
    }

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
    let next_state = {
        let state = active.state.lock().unwrap();
        if state.is_finished() {
            Err("This game has already ended.".to_string())
        } else if let Some(piece) = state.piece_of_user(user_id) {
            let mut copy = state.clone();
            copy.resign(piece);
            Ok(copy)
        } else if is_admin {
            let mut copy = state.clone();
            let loser = copy.turn;
            copy.resign(loser);
            Ok(copy)
        } else {
            Err("Only players in this game can resign.".to_string())
        }
    };

    let updated = match next_state {
        Ok(s) => s,
        Err(msg) => return tell_ephemeral(bot, interaction, &msg).await,
    };

    let render_copy = updated.clone();
    let png = tokio::task::spawn_blocking(move || render_board_png(&render_copy)).await??;
    let card = board_card(&updated, png);
    let finished = updated.clone();
    *active.state.lock().unwrap() = updated;

    record_finished(bot, interaction, finished).await;

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    Ok(())
}

async fn handle_rematch(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    active: &ActiveGame,
    user_id: u64,
) -> Result<()> {
    let fresh = {
        let state = active.state.lock().unwrap();
        if !state.is_finished() {
            Err("Finish or resign the current game first!".to_string())
        } else if state.piece_of_user(user_id).is_none() && !bot.is_admin(interaction.user.id) {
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
    let new_active = Arc::new(ActiveGame {
        state: Mutex::new(updated),
        busy: AtomicBool::new(false),
    });
    GAMES
        .lock()
        .unwrap()
        .insert(interaction.channel_id, new_active);

    interaction
        .create_response(bot, Response::UpdateMessage(card))
        .await?;
    Ok(())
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
        warn!("failed to save Connect 4 match stats: {err:#}");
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
