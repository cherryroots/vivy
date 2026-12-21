//! `/wheel`, with `status` and `history` for everyone and `admin` (ephemeral Components V2 panel) for admins.

use anyhow::Context as _;
use chrono::Utc;
use twilight_interactions::command::{CommandModel, CreateCommand};

use super::actions::{Game, history_png, remember_status, status_message};
use super::{admin, ledger, store};
use crate::core::{Command, CommandCtx, Result, user_error};
use crate::util::discord::{Draft, GuildId};

#[derive(CommandModel, CreateCommand)]
#[command(name = "wheel", desc = "The movie wheel", contexts = "guild")]
pub enum WheelCommand {
    #[command(name = "status")]
    Status(WheelStatus),
    #[command(name = "history")]
    History(WheelHistory),
    #[command(name = "admin")]
    Admin(WheelAdmin),
}

pub fn wheel() -> Command {
    Command::slash::<WheelCommand>(|ctx| Box::pin(run(ctx)))
}

async fn run(ctx: CommandCtx) -> Result<()> {
    match ctx.parse::<WheelCommand>()? {
        WheelCommand::Status(args) => wheel_status(ctx, args).await,
        WheelCommand::History(args) => wheel_history(ctx, args).await,
        WheelCommand::Admin(_) => admin::open_command(ctx.ephemeral()).await,
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "admin",
    desc = "Open the admin panel to manage players, movies, bets, and new seasons (admins)"
)]
pub struct WheelAdmin;

#[derive(CommandModel, CreateCommand)]
#[command(name = "status", desc = "The current round, or an earlier one")]
pub struct WheelStatus {
    /// Which round to show (default: the current one)
    #[command(min_value = 1)]
    round: Option<i64>,
    /// Which season (default: the one being played)
    #[command(min_value = 1)]
    season: Option<i64>,
}

async fn wheel_status(ctx: CommandCtx, args: WheelStatus) -> Result<()> {
    let WheelStatus { round, season } = args;
    let guild = guild(&ctx)?;
    // Looking up names and drawing can take longer than Discord waits for an answer.
    ctx.defer().await?;
    let now = Utc::now().timestamp();
    let game = ctx
        .bot
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let (id, active) = match season {
                None => (store::ensure_season(&tx, guild.get(), now)?, true),
                Some(number) => {
                    let list = store::seasons(&tx, guild.get())?;
                    if list.is_empty() {
                        return Err(user_error(
                            "No wheel seasons yet. Run `/wheel status` to start Season 1.",
                        ));
                    }
                    let found = usize::try_from(number - 1)
                        .ok()
                        .and_then(|n| list.get(n))
                        .ok_or_else(|| {
                            user_error(format!(
                                "This server has {} {}.",
                                list.len(),
                                if list.len() == 1 { "season" } else { "seasons" }
                            ))
                        })?;
                    (found.id, found.ended_at.is_none())
                }
            };
            let season = store::load_season(&tx, id)?;
            tx.commit()?;
            Ok(Game { season, active })
        })
        .await?;

    let count = game.season.rounds.len();
    let index = match round {
        None => count - 1,
        Some(number) => usize::try_from(number - 1)
            .ok()
            .filter(|&n| n < count)
            .ok_or_else(|| user_error(format!("Pick a round from 1 to {count}.")))?,
    };
    let status = status_message(&ctx.bot, guild, &game, index).await?;
    let (name, png) = status.picture;
    let handle = ctx
        .send(Draft::new().file(name, png).components(status.buttons))
        .await?;
    // The current round's message is the one admin commands redraw later.
    if index == count - 1 && game.active {
        let sent = handle.message(&ctx).await?;
        remember_status(&ctx.bot, guild, sent.channel_id, sent.id).await;
    }
    Ok(())
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "history", desc = "Balance history graph for a season")]
pub struct WheelHistory {
    /// Which season (default: the current or latest one)
    #[command(min_value = 1)]
    season: Option<i64>,
}

async fn wheel_history(ctx: CommandCtx, args: WheelHistory) -> Result<()> {
    let WheelHistory { season } = args;
    let guild = guild(&ctx)?;
    // Looking up names and drawing the chart can take longer than Discord waits.
    ctx.defer().await?;
    let loaded = ctx
        .bot
        .db
        .read(move |conn| {
            let id = match season {
                None => match store::active_season(conn, guild.get())? {
                    Some(id) => id,
                    None => store::seasons(conn, guild.get())?
                        .last()
                        .map(|s| s.id)
                        .ok_or_else(|| {
                            user_error(
                                "There's no wheel history yet. Start a game with /wheel status.",
                            )
                        })?,
                },
                Some(number) => {
                    let list = store::seasons(conn, guild.get())?;
                    if list.is_empty() {
                        return Err(user_error(
                            "There's no wheel history yet. Start a game with /wheel status.",
                        ));
                    }
                    usize::try_from(number - 1)
                        .ok()
                        .and_then(|n| list.get(n))
                        .map(|s| s.id)
                        .ok_or_else(|| {
                            user_error(format!(
                                "This server has {} {}.",
                                list.len(),
                                if list.len() == 1 { "season" } else { "seasons" }
                            ))
                        })?
                }
            };
            Ok(store::load_season(conn, id)?)
        })
        .await?;

    let history = ledger::balance_history(&loaded);
    if history.rounds.is_empty() || history.players.is_empty() {
        ctx.say(format!(
            "Season {} has no resolved rounds yet. Check back after the first winner is picked!",
            loaded.number
        ))
        .await?;
        return Ok(());
    }

    let png = history_png(&ctx.bot, guild, &loaded).await?;
    ctx.send(Draft::new().file("wheel-history.png", png))
        .await?;
    Ok(())
}

fn guild(ctx: &CommandCtx) -> Result<GuildId> {
    ctx.guild_id()
        .context("guild_only command without a server")
}

#[cfg(test)]
mod tests {
    #[test]
    fn subcommands_have_short_names() {
        let wheel = super::wheel().definition;
        let names: Vec<&str> = wheel.options.iter().map(|c| c.name.as_ref()).collect();
        assert_eq!(wheel.name, "wheel");
        assert_eq!(names, ["status", "history", "admin"]);
    }
}
