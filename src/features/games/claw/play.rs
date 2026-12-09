//! Interactive `/games claw` runner: starts a 3D MuJoCo arcade claw machine session,
//! handles live D-pad nudges by re-rendering `claw_preview.png` in-place, and runs the
//! full physics drop replay into `claw_play.mp4` inside a Discord Components V2 card.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};

use super::Settings;
use super::ui::{
    self, Action, DropOutcome, Machine, PREVIEW_FILENAME, Phase, VIDEO_FILENAME, WonPrize,
};
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{
    ChannelId, Draft, GuildId, MessageId, UserId, display_name, get_member, member_display_name,
};
use crate::util::mujoco::{MAX_VIDEO_BYTES, Runner, run_script};
use crate::util::people::{Lookup, profile_picture};

const CLAW_SCRIPT: &str = "scripts/mujoco_claw.py";

struct Session {
    id: u32,
    machine: Mutex<Machine>,
    /// Temporary folder holding optional downloaded player avatar PNG for this session.
    _avatar_dir: Option<tempfile::TempDir>,
    avatar_entry: Option<Value>,
    wake: Notify,
}

/// Active claw machine sessions by channel (one machine per channel at a time).
static SESSIONS: LazyLock<Mutex<HashMap<ChannelId, Arc<Session>>>> = LazyLock::new(Mutex::default);

struct Leave(ChannelId, u32);

impl Drop for Leave {
    fn drop(&mut self) {
        let mut sessions = SESSIONS.lock().unwrap();
        if sessions.get(&self.0).is_some_and(|s| s.id == self.1) {
            sessions.remove(&self.0);
        }
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "claw",
    desc = "Play the 3D physics arcade claw machine with live D-pad controls"
)]
pub struct Claw;

#[derive(Debug, Deserialize)]
struct PreviewResponse {
    ok: bool,
    png_path: String,
    prizes: Value,
}

#[derive(Debug, Deserialize)]
struct DropResponse {
    ok: bool,
    won: Vec<WonPrize>,
    near_miss: bool,
    video_path: String,
    prizes: Option<Value>,
}

/// `/games claw`
pub async fn claw(ctx: &CommandCtx, _args: Claw) -> Result<()> {
    let channel = ctx.channel_id();
    let guild = ctx.guild_id();
    let settings = Settings::default();

    {
        let sessions = SESSIONS.lock().unwrap();
        if sessions.contains_key(&channel) {
            return Err(user_error(
                "A claw machine is already running in this channel! Finish or quit it first.",
            ));
        }
    }

    ctx.defer().await?;

    let player_id = ctx.author_id();
    let player_name = resolve_name(&ctx.bot, guild, player_id, ctx.author()).await;
    let game_id = fastrand::u32(..);
    let seed = fastrand::u32(..);

    let (avatar_dir, avatar_entry) =
        download_player_avatar(&ctx.bot, guild, player_id, &player_name).await;

    let mut machine = Machine::new(game_id, player_id.get(), player_name, seed);
    let runner = build_runner(&settings);

    let (png_bytes, prizes) = render_preview(
        &runner,
        &machine,
        avatar_entry.as_ref().map(std::slice::from_ref),
    )
    .await?;
    machine.prizes = Some(prizes);

    let draft = ui::aiming_draft(&machine, Some(png_bytes));
    let session = Arc::new(Session {
        id: game_id,
        machine: Mutex::new(machine),
        _avatar_dir: avatar_dir,
        avatar_entry,
        wake: Notify::new(),
    });

    {
        let mut sessions = SESSIONS.lock().unwrap();
        if sessions.contains_key(&channel) {
            return Err(user_error(
                "A claw machine is already running in this channel! Finish or quit it first.",
            ));
        }
        sessions.insert(channel, session.clone());
    }

    let reply = match ctx.send(draft).await {
        Ok(r) => r,
        Err(err) => {
            SESSIONS.lock().unwrap().remove(&channel);
            return Err(err);
        }
    };
    let message_id = reply.message(ctx).await?.id;

    let bot = ctx.bot.clone();
    let idle_secs = settings.session_seconds;
    bot.tasks.clone().spawn(async move {
        let _leave = Leave(channel, game_id);
        expire_when_idle(&bot, channel, message_id, &session, idle_secs).await;
    });

    Ok(())
}

/// Keeps the session alive while the player interacts, closing it after `idle_secs` of inactivity.
async fn expire_when_idle(
    bot: &BotCtx,
    channel: ChannelId,
    message_id: MessageId,
    session: &Session,
    idle_secs: u64,
) {
    let timeout = Duration::from_secs(idle_secs.max(30));
    loop {
        let closed = { session.machine.lock().unwrap().phase == Phase::Closed };
        if closed {
            return;
        }
        tokio::select! {
            () = bot.shutdown.cancelled() => return,
            () = session.wake.notified() => continue,
            () = tokio::time::sleep(timeout) => {
                let draft = {
                    let mut m = session.machine.lock().unwrap();
                    if m.phase == Phase::Closed {
                        return;
                    }
                    m.close();
                    ui::closed_draft(&m, "⏱️ Claw machine session timed out from inactivity.")
                };
                if let Err(err) = draft.edit(&bot.http, channel, message_id).await {
                    warn!("couldn't close timed-out claw machine message: {err}");
                }
                return;
            }
        }
    }
}

/// Handles D-pad nudges, `DROP CLAW!`, `New Machine`, `Play Again`, and `Quit`.
pub async fn on_component(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some((game_id, action)) = ui::parse_button(action) else {
        return Ok(());
    };

    let session = SESSIONS
        .lock()
        .unwrap()
        .get(&interaction.channel_id)
        .cloned()
        .filter(|s| s.id == game_id);

    let Some(session) = session else {
        interaction
            .create_response(
                bot,
                Response::Message(
                    Draft::new()
                        .content("This claw machine session has ended. Run `/games claw` to start a new one!")
                        .ephemeral(),
                ),
            )
            .await?;
        return Ok(());
    };

    // Only the player who started the machine (or an admin) can operate it.
    let (allowed, owner_name) = {
        let m = session.machine.lock().unwrap();
        let is_owner =
            interaction.user.id.get() == m.player_id || bot.is_admin(interaction.user.id);
        (is_owner, m.player_name.clone())
    };
    if !allowed {
        interaction
            .create_response(
                bot,
                Response::Message(
                    Draft::new()
                        .content(format!(
                            "Only **{}** can control this claw machine — run `/games claw` to start your own!",
                            crate::features::games::escape(&owner_name)
                        ))
                        .ephemeral(),
                ),
            )
            .await?;
        return Ok(());
    }

    session.wake.notify_one();
    let settings = Settings::default();
    let runner = build_runner(&settings);

    match action {
        Action::Quit => {
            let draft = {
                let mut m = session.machine.lock().unwrap();
                m.close();
                ui::closed_draft(&m, "✖️ Walked away from the claw machine.")
            };
            session.wake.notify_one();
            interaction
                .create_response(bot, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        }

        Action::Move(dir) => {
            let snapshot = {
                let mut m = session.machine.lock().unwrap();
                if !m.nudge(dir) { None } else { Some(m.clone()) }
            };
            let Some(snapshot) = snapshot else {
                interaction.defer(bot).await?;
                return Ok(());
            };

            interaction.defer(bot).await?;
            match render_preview(&runner, &snapshot, None).await {
                Ok((png_bytes, _)) => {
                    let draft = ui::aiming_draft(&snapshot, Some(png_bytes));
                    interaction.edit_response(bot, draft).await?;
                }
                Err(err) => {
                    warn!("claw preview render failed: {err:#}");
                    interaction
                        .create_followup(
                            bot,
                            Draft::new()
                                .content(format!("⚠️ Couldn't update claw preview: {err}"))
                                .ephemeral(),
                        )
                        .await?;
                }
            }
            return Ok(());
        }

        Action::Reset | Action::PlayAgain => {
            let snapshot = {
                let mut m = session.machine.lock().unwrap();
                if m.phase == Phase::Dropping {
                    None
                } else {
                    m.reset(fastrand::u32(..));
                    Some(m.clone())
                }
            };
            let Some(mut snapshot) = snapshot else {
                interaction.defer(bot).await?;
                return Ok(());
            };

            interaction.defer(bot).await?;
            match render_preview(
                &runner,
                &snapshot,
                session.avatar_entry.as_ref().map(std::slice::from_ref),
            )
            .await
            {
                Ok((png_bytes, prizes)) => {
                    snapshot.prizes = Some(prizes.clone());
                    {
                        let mut m = session.machine.lock().unwrap();
                        if m.seed == snapshot.seed {
                            m.prizes = Some(prizes);
                        }
                    }
                    let draft = ui::aiming_draft(&snapshot, Some(png_bytes));
                    interaction.edit_response(bot, draft).await?;
                }
                Err(err) => {
                    warn!("claw reset preview failed: {err:#}");
                    interaction
                        .create_followup(
                            bot,
                            Draft::new()
                                .content(format!("⚠️ Couldn't restock the claw machine: {err}"))
                                .ephemeral(),
                        )
                        .await?;
                }
            }
            return Ok(());
        }

        Action::Drop => {
            let snapshot = {
                let mut m = session.machine.lock().unwrap();
                if !m.begin_drop() {
                    None
                } else {
                    Some(m.clone())
                }
            };
            let Some(snapshot) = snapshot else {
                interaction.defer(bot).await?;
                return Ok(());
            };

            // Immediately disable D-pad controls with a "Grabbing..." state.
            let grabbing = ui::grabbing_draft(&snapshot);
            interaction
                .create_response(bot, Response::UpdateMessage(grabbing))
                .await?;

            let channel = interaction.channel_id;
            let message_id = interaction.message.id;

            match render_drop(&runner, &snapshot).await {
                Ok((outcome, mp4_bytes, updated_prizes)) => {
                    info!(
                        "claw drop finished for {}: won={} near_miss={}",
                        snapshot.player_name,
                        outcome.won.len(),
                        outcome.near_miss
                    );
                    let draft = {
                        let mut m = session.machine.lock().unwrap();
                        if let Some(p) = updated_prizes {
                            m.prizes = Some(p);
                        }
                        m.finish_drop(outcome.clone());
                        ui::result_draft(&m, &outcome, mp4_bytes)
                    };
                    if let Err(err) = draft.edit(&bot.http, channel, message_id).await {
                        warn!("couldn't update claw machine with drop replay: {err}");
                    }
                }
                Err(err) => {
                    warn!("claw drop simulation failed: {err:#}");
                    let draft = {
                        let mut m = session.machine.lock().unwrap();
                        m.phase = Phase::Aiming;
                        ui::aiming_draft(&m, None)
                    };
                    let _ = draft.edit(&bot.http, channel, message_id).await;
                    let _ = interaction
                        .create_followup(
                            bot,
                            Draft::new()
                                .content(format!("⚠️ Couldn't render the claw drop: {err}"))
                                .ephemeral(),
                        )
                        .await;
                }
            }
            return Ok(());
        }
    }
}

fn build_runner(settings: &Settings) -> Runner {
    Runner::from_config(settings.python.as_deref(), settings.timeout_secs)
}

async fn render_preview(
    runner: &Runner,
    machine: &Machine,
    avatars: Option<&[Value]>,
) -> anyhow::Result<(Vec<u8>, Value)> {
    let dir = tempfile::tempdir()?;
    let png_path = dir.path().join(PREVIEW_FILENAME);

    let payload = json!({
        "mode": "preview",
        "seed": machine.seed,
        "claw_x": machine.claw_x(),
        "claw_y": machine.claw_y(),
        "prizes": machine.prizes,
        "avatars": avatars.unwrap_or(&[]),
        "output_png": png_path.to_string_lossy(),
    });

    let raw = run_script(runner, CLAW_SCRIPT, &payload).await?;
    let parsed: PreviewResponse = serde_json::from_value(raw)?;
    if !parsed.ok {
        anyhow::bail!("claw preview script reported failure");
    }

    let png_bytes = tokio::fs::read(&parsed.png_path).await?;
    if png_bytes.is_empty() {
        anyhow::bail!("rendered claw preview PNG is empty");
    }
    Ok((png_bytes, parsed.prizes))
}

async fn render_drop(
    runner: &Runner,
    machine: &Machine,
) -> anyhow::Result<(DropOutcome, Vec<u8>, Option<Value>)> {
    let dir = tempfile::tempdir()?;
    let mp4_path = dir.path().join(VIDEO_FILENAME);

    let payload = json!({
        "mode": "drop",
        "seed": machine.seed,
        "claw_x": machine.claw_x(),
        "claw_y": machine.claw_y(),
        "prizes": machine.prizes,
        "output_mp4": mp4_path.to_string_lossy(),
    });

    let raw = run_script(runner, CLAW_SCRIPT, &payload).await?;
    let parsed: DropResponse = serde_json::from_value(raw)?;
    if !parsed.ok {
        anyhow::bail!("claw drop script reported failure");
    }

    let mp4_bytes = tokio::fs::read(&parsed.video_path).await?;
    if mp4_bytes.is_empty() {
        anyhow::bail!("rendered claw drop MP4 is empty");
    }
    if mp4_bytes.len() > MAX_VIDEO_BYTES {
        anyhow::bail!(
            "rendered claw video ({:.1} MB) exceeds Discord's 10 MB limit",
            mp4_bytes.len() as f64 / (1024.0 * 1024.0)
        );
    }

    let outcome = DropOutcome {
        won: parsed.won,
        near_miss: parsed.near_miss,
    };
    Ok((outcome, mp4_bytes, parsed.prizes))
}

async fn download_player_avatar(
    bot: &BotCtx,
    guild: Option<GuildId>,
    player_id: UserId,
    player_name: &str,
) -> (Option<tempfile::TempDir>, Option<Value>) {
    let Ok(dir) = tempfile::tempdir() else {
        return (None, None);
    };
    let lookup = Lookup {
        bot: bot.bot_id,
        guild,
        asker: player_id,
    };
    match profile_picture(&bot.http, &lookup, Some(&player_id.to_string()), 128).await {
        Ok(pic) => {
            let path = dir.path().join("player_avatar.png");
            if tokio::fs::write(&path, &pic.image.data).await.is_ok() {
                let entry = json!({
                    "name": player_name,
                    "avatar_png": path.to_string_lossy(),
                });
                return (Some(dir), Some(entry));
            }
            (None, None)
        }
        Err(err) => {
            warn!("claw: couldn't download avatar for {player_id}: {err:#}");
            (None, None)
        }
    }
}

async fn resolve_name(
    bot: &BotCtx,
    guild: Option<GuildId>,
    user_id: UserId,
    fallback: &twilight_model::user::User,
) -> String {
    if let Some(guild) = guild
        && let Ok(member) = get_member(&bot.http, guild, user_id).await
    {
        return member_display_name(&member).to_string();
    }
    display_name(fallback).to_string()
}
