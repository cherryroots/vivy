//! Slash command: `/routines`.

use chrono_tz::Tz;
use twilight_interactions::command::{CommandModel, CreateCommand};

use super::{store, ui};
use crate::core::{Command, CommandCtx, Result, settings};

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "routines",
    desc = "List and manage your scheduled proactive routines"
)]
pub struct RoutinesCommand;

pub fn routines() -> Command {
    Command::slash::<RoutinesCommand>(|ctx| Box::pin(list(ctx)))
}

async fn list(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let user = ctx.author_id();
    let guild = ctx.guild_id().map(|g| g.get());
    let is_admin = ctx.bot.is_admin(user);
    let show_owners = is_admin && guild.is_some();

    let tasks = ctx
        .bot
        .db
        .call(move |conn| {
            if let Some(guild_id) = guild
                && is_admin
            {
                Ok(store::list_for_guild(conn, guild_id)?)
            } else {
                Ok(store::list_for_user(conn, user.get(), guild)?)
            }
        })
        .await?;
    let user_zone = settings::timezone(&ctx.bot.db, user).await?;
    let tz_unset = user_zone.is_none();
    let zone = user_zone.unwrap_or(Tz::UTC);
    let running = super::scheduler::snapshot(&super::shared_in_flight());
    let draft = ui::list_draft(&tasks, 0, None, zone, tz_unset, show_owners, &running);
    ctx.send(draft).await?;
    Ok(())
}
