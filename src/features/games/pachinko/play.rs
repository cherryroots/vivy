//! Running 3D MuJoCo Pachinko sessions: `/games pachinko`, live preview updates, physics
//! drops via `scripts/mujoco_pachinko.py`, and Components V2 card updates.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context as _, bail};
use serde_json::json;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};

use super::Settings;
use super::ui::{self, Action, DEFAULT_BALLS, DropOutput, Lane, MAX_BALLS, Power, Session};
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{Draft, display_name, get_member, member_display_name};
use crate::util::mujoco::{MAX_VIDEO_BYTES, Runner, run_script};

const PACHINKO_SCRIPT: &str = "scripts/mujoco_pachinko.py";

/// Active pachinko machines keyed by session ID.
static SESSIONS: LazyLock<Mutex<HashMap<u32, Arc<Mutex<Session>>>>> = LazyLock::new(Mutex::default);

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "pachinko",
    desc = "Drop pachinko balls down a 3D MuJoCo arcade board"
)]
pub struct Pachinko {
    /// How many balls to cascade down the board (1 to 50, default 30)
    #[command(min_value = 1, max_value = 50)]
    pub balls: Option<i64>,
}

/// `/games pachinko`
pub async fn pachinko(ctx: &CommandCtx, args: Pachinko) -> Result<()> {
    ctx.defer().await?;

    let num_balls = args
        .balls
        .map(|n| n.clamp(1, i64::from(MAX_BALLS)) as u8)
        .unwrap_or(DEFAULT_BALLS);
    let owner_id = ctx.author_id();
    let owner_name = match ctx.guild_id() {
        Some(guild) => match get_member(&ctx.bot.http, guild, owner_id).await {
            Ok(member) => member_display_name(&member).to_string(),
            Err(_) => display_name(ctx.author()).to_string(),
        },
        None => display_name(ctx.author()).to_string(),
    };

    let session_id = fastrand::u32(..);
    let session = Session::new(session_id, owner_id.get(), owner_name, num_balls);
    let settings = Settings::default();

    let preview_png = render_preview(&settings, session.lane, session.power)
        .await
        .map_err(|err| {
            warn!("pachinko preview render failed: {err:#}");
            user_error(format!("Couldn't render the pachinko board: {err}"))
        })?;

    let draft = ui::preview_draft(&session, preview_png);
    SESSIONS
        .lock()
        .unwrap()
        .insert(session_id, Arc::new(Mutex::new(session)));

    ctx.send(draft).await?;
    Ok(())
}

/// Handles lane, power, DROP!, Drop Again, and Quit button presses.
pub async fn on_component(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some((session_id, action)) = ui::parse_button(action) else {
        return Ok(());
    };

    let entry = SESSIONS.lock().unwrap().get(&session_id).cloned();
    let Some(entry) = entry else {
        let reply = Draft::new()
            .content("This pachinko session has ended. Start a new one with `/games pachinko`!")
            .ephemeral();
        interaction
            .create_response(bot, Response::Message(reply))
            .await?;
        return Ok(());
    };

    let user_id = interaction.user.id;
    let is_admin = bot.is_admin(user_id);

    enum Decision {
        Tell(&'static str),
        Close(Draft),
        Run(Session),
    }

    // Check ownership and busy lock before any `.await`.
    let decision = {
        let mut session = entry.lock().unwrap();
        if session.owner_id != user_id.get() && !is_admin {
            Decision::Tell(
                "This is someone else's pachinko machine! Start your own with `/games pachinko`.",
            )
        } else if session.busy {
            Decision::Tell("Balls are already dropping — wait a moment for them to settle!")
        } else {
            match action {
                Action::Quit => Decision::Close(ui::closed_draft(&session)),
                Action::Lane(lane) => {
                    session.lane = lane;
                    session.busy = true;
                    Decision::Run(session.clone())
                }
                Action::Power(power) => {
                    session.power = power;
                    session.busy = true;
                    Decision::Run(session.clone())
                }
                Action::Again | Action::Drop => {
                    session.busy = true;
                    Decision::Run(session.clone())
                }
            }
        }
    };

    let snapshot = match decision {
        Decision::Tell(msg) => {
            let reply = Draft::new().content(msg).ephemeral();
            interaction
                .create_response(bot, Response::Message(reply))
                .await?;
            return Ok(());
        }
        Decision::Close(closed) => {
            SESSIONS.lock().unwrap().remove(&session_id);
            interaction
                .create_response(bot, Response::UpdateMessage(closed))
                .await?;
            return Ok(());
        }
        Decision::Run(snapshot) => snapshot,
    };

    let settings = Settings::default();

    match action {
        Action::Lane(_) | Action::Power(_) | Action::Again => {
            interaction.defer(bot).await?;
            let rendered = render_preview(&settings, snapshot.lane, snapshot.power).await;
            entry.lock().unwrap().busy = false;

            match rendered {
                Ok(png) => {
                    let draft = ui::preview_draft(&snapshot, png);
                    interaction.edit_response(bot, draft).await?;
                }
                Err(err) => {
                    warn!("pachinko preview update failed: {err:#}");
                    let notice = Draft::new()
                        .content(format!("Couldn't update the pachinko preview: {err}"))
                        .ephemeral();
                    let _ = interaction.create_followup(bot, notice).await;
                }
            }
        }
        Action::Drop => {
            // Immediately show simulating state with disabled buttons.
            interaction
                .create_response(
                    bot,
                    Response::UpdateMessage(ui::simulating_draft(&snapshot)),
                )
                .await?;

            let drop_result =
                render_drop(&settings, snapshot.lane, snapshot.power, snapshot.num_balls).await;

            match drop_result {
                Ok((output, mp4)) => {
                    let updated = {
                        let mut session = entry.lock().unwrap();
                        session.rounds_played += 1;
                        session.session_points += output.total_points;
                        session.busy = false;
                        session.clone()
                    };
                    info!(
                        session_id,
                        lane = updated.lane.label(),
                        power = updated.power.label(),
                        points = output.total_points,
                        jackpot = output.hit_jackpot(),
                        "pachinko drop complete"
                    );
                    let draft = ui::result_draft(&updated, &output, mp4);
                    if let Err(err) = interaction.edit_response(bot, draft).await {
                        warn!("couldn't update pachinko result card: {err:#}");
                    }
                }
                Err(err) => {
                    entry.lock().unwrap().busy = false;
                    warn!("pachinko drop failed: {err:#}");
                    let notice = Draft::new()
                        .content(format!("Pachinko physics drop failed: {err}"))
                        .ephemeral();
                    let _ = interaction.create_followup(bot, notice).await;
                }
            }
        }
        Action::Quit => unreachable!("handled above"),
    }

    Ok(())
}

/// Renders a 480x720 portrait preview PNG of the pachinko parlor board with the selected lane & power.
async fn render_preview(settings: &Settings, lane: Lane, power: Power) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir().context("creating temporary folder for pachinko preview")?;
    let output_png = dir.path().join("pachinko_preview.png");
    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);

    let payload = json!({
        "mode": "preview",
        "lane": lane.index(),
        "power": power.as_str(),
        "output_png": output_png.to_string_lossy(),
    });

    run_script(&runner, PACHINKO_SCRIPT, &payload).await?;

    let png = tokio::fs::read(&output_png)
        .await
        .context("reading rendered pachinko preview PNG")?;
    if png.is_empty() {
        bail!("rendered pachinko preview PNG is empty");
    }
    Ok(png)
}

/// Simulates a full 3D pachinko drop and returns the structured pocket results + H.264 MP4.
async fn render_drop(
    settings: &Settings,
    lane: Lane,
    power: Power,
    num_balls: u8,
) -> anyhow::Result<(DropOutput, Vec<u8>)> {
    let dir = tempfile::tempdir().context("creating temporary folder for pachinko drop")?;
    let output_mp4 = dir.path().join("pachinko.mp4");
    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);

    let payload = json!({
        "mode": "drop",
        "lane": lane.index(),
        "power": power.as_str(),
        "num_balls": num_balls,
        "output_mp4": output_mp4.to_string_lossy(),
    });

    let raw = run_script(&runner, PACHINKO_SCRIPT, &payload).await?;
    let output: DropOutput =
        serde_json::from_value(raw).context("parsing pachinko drop output JSON")?;

    let mp4 = tokio::fs::read(&output_mp4)
        .await
        .context("reading rendered pachinko MP4")?;
    if mp4.is_empty() {
        bail!("rendered pachinko MP4 is empty");
    }
    if mp4.len() > MAX_VIDEO_BYTES {
        bail!(
            "rendered pachinko MP4 is too large for Discord ({:.1} MB)",
            mp4.len() as f64 / (1024.0 * 1024.0)
        );
    }

    Ok((output, mp4))
}
