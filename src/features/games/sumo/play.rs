//! Running Ragdoll Sumo matches: `/games sumo` opens a lobby (or runs an instant 1v1 duel
//! when `@opponent` is given), downloads fighter avatars, runs `scripts/mujoco_sumo.py` via
//! `crate::util::mujoco::run_script`, and posts the MP4 replay and elimination breakdown.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use chrono::Utc;
use serde_json::json;
use tokio::sync::Notify;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::user::User;

use super::Settings;
use super::lobby::{
    self, Action, CancelOutcome, Fighter, Hazard, JoinOutcome, LeaveOutcome, Lobby, LobbyState,
    MatchOutput, StartOutcome,
};
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::util::discord::{
    ChannelId, Draft, GuildId, MessageId, UserId, display_name, get_member, member_display_name,
    member_name,
};
use crate::util::mujoco::{Runner, run_script};
use crate::util::people::{Lookup, profile_picture};

/// Discord's standard upload cap for bot attachments.
const MAX_VIDEO_BYTES: usize = 10 * 1024 * 1024;
const SUMO_SCRIPT: &str = "scripts/mujoco_sumo.py";

struct Running {
    id: u32,
    closes_at: i64,
    lobby: Mutex<Lobby>,
    wake: Notify,
}

/// Active sumo games by channel so each channel runs at most one at a time.
static GAMES: LazyLock<Mutex<HashMap<ChannelId, Arc<Running>>>> = LazyLock::new(Mutex::default);

/// Removes the channel entry from [`GAMES`] when dropped, however the match ends.
struct Leave(ChannelId);

impl Drop for Leave {
    fn drop(&mut self) {
        GAMES.lock().unwrap().remove(&self.0);
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "sumo",
    desc = "3D ragdoll sumo duel or brawl on a suspended dohyo"
)]
pub struct Sumo {
    /// Challenge someone directly for an instant 1v1 duel
    pub opponent: Option<User>,
    /// Arena hazard (default: chaos)
    pub hazard: Option<Hazard>,
}

/// `/games sumo`
pub async fn sumo(ctx: &CommandCtx, args: Sumo) -> Result<()> {
    let guild = ctx
        .guild_id()
        .ok_or_else(|| user_error("Ragdoll Sumo only works in a server."))?;
    let channel = ctx.channel_id();
    let hazard = args.hazard.unwrap_or(Hazard::Chaos);
    let settings = Settings::default();

    let host_id = ctx.author_id();
    let host_name = resolve_name(&ctx.bot, guild, host_id, ctx.author()).await;

    // Instant 1v1 duel when `@opponent` is supplied.
    if let Some(opponent) = args.opponent {
        if opponent.id == host_id {
            return Err(user_error("You can't sumo wrestle yourself!"));
        }
        let opp_name = resolve_name(&ctx.bot, guild, opponent.id, &opponent).await;

        let mut lobby = Lobby::new(host_id.get(), host_name, hazard);
        lobby.join(opponent.id.get(), opp_name);
        lobby.state = LobbyState::Started;
        let fighters = lobby.fighters.clone();

        let running = Arc::new(Running {
            id: fastrand::u32(..),
            closes_at: Utc::now().timestamp(),
            lobby: Mutex::new(lobby),
            wake: Notify::new(),
        });
        {
            let mut games = GAMES.lock().unwrap();
            if games.contains_key(&channel) {
                return Err(user_error(
                    "A sumo match is already running in this channel.",
                ));
            }
            games.insert(channel, running);
        }
        let leave = Leave(channel);

        ctx.say(format!(
            "🥋 **Ragdoll Sumo 1v1!** {} vs {} ({} {}) — simulating the ring…",
            crate::features::games::escape(&fighters[0].name),
            crate::features::games::escape(&fighters[1].name),
            hazard.emoji(),
            hazard.label(),
        ))
        .await?;

        let bot = ctx.bot.clone();
        bot.tasks.clone().spawn(async move {
            run_and_post(&bot, guild, channel, host_id, &fighters, hazard, &settings).await;
            drop(leave);
        });
        return Ok(());
    }

    // Open a multi-fighter lobby (2 to 8 players).
    let closes_at = Utc::now().timestamp() + settings.lobby_seconds as i64;
    let game_id = fastrand::u32(..);
    let lobby = Lobby::new(host_id.get(), host_name, hazard);
    let (embed, components) = lobby::lobby_message(game_id, &lobby, closes_at);

    let running = Arc::new(Running {
        id: game_id,
        closes_at,
        lobby: Mutex::new(lobby),
        wake: Notify::new(),
    });
    {
        let mut games = GAMES.lock().unwrap();
        if games.contains_key(&channel) {
            return Err(user_error(
                "A sumo match is already running in this channel.",
            ));
        }
        games.insert(channel, running.clone());
    }
    let leave = Leave(channel);

    let reply = ctx
        .send(Draft::new().embed(embed).components(components))
        .await?;
    let message_id = reply.message(ctx).await?.id;

    let bot = ctx.bot.clone();
    bot.tasks.clone().spawn(async move {
        wait_and_run(
            &bot, guild, channel, message_id, host_id, &running, &settings,
        )
        .await;
        drop(leave);
    });
    Ok(())
}

/// Waits for the host to press Start or Cancel (or for the lobby timer to expire), then runs
/// the physics match if started.
async fn wait_and_run(
    bot: &BotCtx,
    guild: GuildId,
    channel: ChannelId,
    message_id: MessageId,
    host_id: UserId,
    running: &Running,
    settings: &Settings,
) {
    let wait_for = Duration::from_secs(settings.lobby_seconds);
    tokio::select! {
        () = bot.shutdown.cancelled() => return,
        () = running.wake.notified() => {}
        () = tokio::time::sleep(wait_for) => {}
    }

    let (state, fighters, hazard, closed_embed) = {
        let mut lobby = running.lobby.lock().unwrap();
        if lobby.state == LobbyState::Open {
            lobby.state = LobbyState::Cancelled;
            let embed =
                lobby::closed_lobby_embed(&lobby, "Lobby timed out before the match began.");
            (LobbyState::Cancelled, Vec::new(), lobby.hazard, embed)
        } else if lobby.state == LobbyState::Started {
            let embed = lobby::closed_lobby_embed(
                &lobby,
                "🔔 **Fight!** Simulating the 3D ragdoll sumo match…",
            );
            (
                LobbyState::Started,
                lobby.fighters.clone(),
                lobby.hazard,
                embed,
            )
        } else {
            let embed = lobby::closed_lobby_embed(&lobby, "Match cancelled.");
            (LobbyState::Cancelled, Vec::new(), lobby.hazard, embed)
        }
    };

    if let Err(err) = Draft::new()
        .embed(closed_embed)
        .components(Vec::new())
        .edit(&bot.http, channel, message_id)
        .await
    {
        warn!("couldn't update sumo lobby message: {err}");
    }

    if state == LobbyState::Started {
        run_and_post(bot, guild, channel, host_id, &fighters, hazard, settings).await;
    }
}

/// Handles Join / Leave / Start / Cancel button presses for an open sumo lobby.
pub async fn on_component(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some((game_id, action)) = lobby::parse_button(action) else {
        return Ok(());
    };
    let running = GAMES
        .lock()
        .unwrap()
        .get(&interaction.channel_id)
        .cloned()
        .filter(|r| r.id == game_id);

    let Some(running) = running else {
        let reply = Draft::new().content("This sumo lobby is over.").ephemeral();
        interaction
            .create_response(bot, Response::Message(reply))
            .await?;
        return Ok(());
    };

    let user_id = interaction.user.id;
    let is_admin = bot.is_admin(user_id);
    let nick = interaction.member.as_ref().and_then(|m| m.nick.as_deref());
    let name = member_name(nick, &interaction.user).to_string();

    enum Reply {
        Update(Box<Draft>),
        Tell(&'static str),
    }

    let (reply, wake) = {
        let mut lobby = running.lobby.lock().unwrap();
        match action {
            Action::Join => match lobby.join(user_id.get(), name) {
                JoinOutcome::Joined => {
                    let (embed, comps) =
                        lobby::lobby_message(running.id, &lobby, running.closes_at);
                    (
                        Reply::Update(Box::new(Draft::new().embed(embed).components(comps))),
                        false,
                    )
                }
                JoinOutcome::AlreadyIn => (Reply::Tell("You're already in the ring!"), false),
                JoinOutcome::Full => (Reply::Tell("The ring is full (8 fighters max)."), false),
                JoinOutcome::Closed => (Reply::Tell("This sumo lobby is already closed."), false),
            },
            Action::Leave => match lobby.leave(user_id.get()) {
                LeaveOutcome::Left => {
                    let (embed, comps) =
                        lobby::lobby_message(running.id, &lobby, running.closes_at);
                    (
                        Reply::Update(Box::new(Draft::new().embed(embed).components(comps))),
                        false,
                    )
                }
                LeaveOutcome::NotIn => (Reply::Tell("You aren't in the ring."), false),
                LeaveOutcome::Closed => (Reply::Tell("This sumo lobby is already closed."), false),
            },
            Action::Start => match lobby.start(user_id.get(), is_admin) {
                StartOutcome::Started => {
                    let embed = lobby::closed_lobby_embed(
                        &lobby,
                        "🔔 **Fight!** Simulating the 3D ragdoll sumo match…",
                    );
                    (
                        Reply::Update(Box::new(Draft::new().embed(embed).components(Vec::new()))),
                        true,
                    )
                }
                StartOutcome::NotHost => (Reply::Tell("Only the host can start the match."), false),
                StartOutcome::TooFew => (
                    Reply::Tell("Need at least 2 fighters to start a sumo match."),
                    false,
                ),
                StartOutcome::Closed => (Reply::Tell("This sumo lobby is already closed."), false),
            },
            Action::Cancel => match lobby.cancel(user_id.get(), is_admin) {
                CancelOutcome::Cancelled => {
                    let embed = lobby::closed_lobby_embed(&lobby, "Match cancelled.");
                    (
                        Reply::Update(Box::new(Draft::new().embed(embed).components(Vec::new()))),
                        true,
                    )
                }
                CancelOutcome::NotHost => {
                    (Reply::Tell("Only the host can cancel the lobby."), false)
                }
                CancelOutcome::Closed => (Reply::Tell("This sumo lobby is already closed."), false),
            },
        }
    };

    if wake {
        running.wake.notify_one();
    }

    match reply {
        Reply::Update(draft) => {
            interaction
                .create_response(bot, Response::UpdateMessage(*draft))
                .await?;
        }
        Reply::Tell(text) => {
            interaction
                .create_response(
                    bot,
                    Response::Message(Draft::new().content(text).ephemeral()),
                )
                .await?;
        }
    }
    Ok(())
}

/// Downloads fighter avatars, runs `scripts/mujoco_sumo.py`, and posts the MP4 + results.
async fn run_and_post(
    bot: &BotCtx,
    guild: GuildId,
    channel: ChannelId,
    asker: UserId,
    fighters: &[Fighter],
    hazard: Hazard,
    settings: &Settings,
) {
    match simulate_match(bot, guild, asker, fighters, hazard, settings).await {
        Ok((summary, video_bytes)) => {
            info!(
                "Ragdoll Sumo finished ({} fighters, hazard={})",
                fighters.len(),
                hazard.as_str()
            );
            if let Err(err) = Draft::new()
                .content(summary)
                .file("sumo.mp4", video_bytes)
                .send(&bot.http, channel)
                .await
            {
                warn!("couldn't post sumo replay: {err}");
            }
        }
        Err(err) => {
            warn!("Ragdoll Sumo simulation failed: {err:#}");
            let _ = Draft::new()
                .content(format!("⚠️ Couldn't render the sumo match: {err}"))
                .send(&bot.http, channel)
                .await;
        }
    }
}

async fn simulate_match(
    bot: &BotCtx,
    guild: GuildId,
    asker: UserId,
    fighters: &[Fighter],
    hazard: Hazard,
    settings: &Settings,
) -> anyhow::Result<(String, Vec<u8>)> {
    let dir = tempfile::tempdir()?;
    let lookup = Lookup {
        bot: bot.bot_id,
        guild: Some(guild),
        asker,
    };

    let mut fighter_entries = Vec::with_capacity(fighters.len());
    for (i, fighter) in fighters.iter().enumerate() {
        let avatar_path = match profile_picture(
            &bot.http,
            &lookup,
            Some(&fighter.user_id.to_string()),
            128,
        )
        .await
        {
            Ok(pic) => {
                let path = dir.path().join(format!("avatar_{i}.png"));
                if tokio::fs::write(&path, &pic.image.data).await.is_ok() {
                    Some(path.to_string_lossy().into_owned())
                } else {
                    None
                }
            }
            Err(err) => {
                warn!(
                    "sumo: couldn't download avatar for {}: {err:#}",
                    fighter.user_id
                );
                None
            }
        };

        fighter_entries.push(json!({
            "name": fighter.name,
            "avatar_png": avatar_path,
            "color": [
                f64::from(fighter.color[0]) / 255.0,
                f64::from(fighter.color[1]) / 255.0,
                f64::from(fighter.color[2]) / 255.0,
            ],
        }));
    }

    let mp4_path = dir.path().join("sumo.mp4");
    let payload = json!({
        "fighters": fighter_entries,
        "hazard": hazard.as_str(),
        "output_mp4": mp4_path.to_string_lossy(),
    });

    let python = settings
        .python
        .clone()
        .or_else(|| std::env::var("VIVY_MUJOCO_PYTHON").ok())
        .unwrap_or_else(|| "python3".to_string());
    let runner = Runner {
        python,
        timeout_secs: settings.timeout_secs,
    };

    let raw = run_script(&runner, SUMO_SCRIPT, &payload).await?;
    let output: MatchOutput = serde_json::from_value(raw)?;
    if !output.ok {
        anyhow::bail!("sumo simulator reported failure");
    }

    let video_bytes = tokio::fs::read(&output.video_path).await?;
    if video_bytes.len() > MAX_VIDEO_BYTES {
        anyhow::bail!(
            "rendered sumo video ({:.1} MB) exceeds Discord's 10 MB limit",
            video_bytes.len() as f64 / (1024.0 * 1024.0)
        );
    }

    let summary = lobby::format_match_result(fighters, hazard, &output);
    Ok((summary, video_bytes))
}

async fn resolve_name(bot: &BotCtx, guild: GuildId, user_id: UserId, fallback: &User) -> String {
    if let Ok(member) = get_member(&bot.http, guild, user_id).await {
        return member_display_name(&member).to_string();
    }
    display_name(fallback).to_string()
}
