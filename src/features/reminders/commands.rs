//! Slash command: `/timezone` (reminders management moved into `/dashboard`).

use chrono::{DateTime, Utc};
use twilight_interactions::command::{CommandModel, CreateCommand};

use super::ui;
use crate::core::interaction::{Choice, Typed, choice};
use crate::core::{Command, CommandCtx, Result, settings, user_error};
use crate::util::schedule as parse;

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "timezone",
    desc = "Set your timezone, used for reminders, routines, and when Vivy talks about times"
)]
pub struct TimezoneCommand {
    /// A zone like Europe/Oslo or an abbreviation like CET. Leave empty to see yours.
    #[command(autocomplete = true)]
    zone: Option<String>,
}

pub fn timezone() -> Command {
    Command::slash::<TimezoneCommand>(|ctx| Box::pin(set_timezone(ctx)))
        .autocomplete(|_, typed| Box::pin(autocomplete_zone(typed)))
}

async fn set_timezone(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let TimezoneCommand { zone } = ctx.parse()?;
    let db = &ctx.bot.db;
    let user = ctx.author_id();

    let Some(name) = zone else {
        let saved = settings::timezone(db, user).await?;
        let parent = ctx
            .bot
            .resolve_thread_parent_async(ctx.guild_id(), ctx.channel_id(), ctx.thread_parent_id())
            .await;
        let show_dash =
            ctx.bot
                .allows_with_parent("dashboard", ctx.guild_id(), ctx.channel_id(), parent);
        ctx.send(ui::timezone_dashboard_draft(
            saved,
            Utc::now(),
            None,
            show_dash,
        ))
        .await?;
        return Ok(());
    };

    let zone = parse::lookup_zone(name.trim()).ok_or_else(|| {
        user_error(format!(
            "I don't know the timezone \"{name}\". Pick one from the list, like Europe/Oslo."
        ))
    })?;
    settings::set_timezone(db, user, zone).await?;
    // Echo what was typed when it was an abbreviation, so "CET" doesn't just come back as
    // "Europe/Paris" with no explanation.
    let typed = name.trim().to_ascii_uppercase();
    let shown = if typed == zone.name().to_ascii_uppercase() {
        format!("**{zone}**")
    } else {
        format!("**{typed}** ({zone})")
    };
    ctx.say(format!(
        "Your timezone is now {shown}. {}",
        local_time(zone)
    ))
    .await?;
    Ok(())
}

pub(super) fn local_time(zone: chrono_tz::Tz) -> String {
    format!(
        "It's {} there now.",
        Utc::now().with_timezone(&zone).format("%H:%M")
    )
}

/// Suggests zone names containing what the user typed so far with live local clocks:
/// the abbreviations Vivy knows ("CET") first, then the long names ("Europe/Oslo").
async fn autocomplete_zone(typed: Typed) -> Result<Vec<Choice>> {
    Ok(zone_choices(&typed.value, Utc::now()))
}

fn zone_choices(typed: &str, now: DateTime<Utc>) -> Vec<Choice> {
    let partial = typed.to_lowercase();
    let short = parse::ZONE_ABBREVIATIONS
        .iter()
        .copied()
        .filter(|name| name.to_lowercase().starts_with(&partial))
        .map(|name| {
            let label = parse::lookup_zone(name)
                .map(|tz| ui::format_zone_label(name, tz, now))
                .unwrap_or_else(|| name.to_string());
            choice(label, name)
        });
    let long = chrono_tz::TZ_VARIANTS
        .iter()
        .copied()
        .filter(|zone| {
            let name = zone.name();
            name.contains('/') && name.to_lowercase().contains(&partial)
        })
        .map(|zone| choice(ui::format_zone_label(zone.name(), zone, now), zone.name()));
    short.chain(long).take(25).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use twilight_model::application::command::CommandOptionChoiceValue;

    #[test]
    fn zone_choices_show_live_local_clock_and_preserve_iana_value() {
        let now = Utc.with_ymd_and_hms(2026, 7, 15, 19, 15, 0).unwrap();
        let choices = zone_choices("oslo", now);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].name, "Europe/Oslo — 21:15 (CEST)");
        assert_eq!(
            choices[0].value,
            CommandOptionChoiceValue::String("Europe/Oslo".to_string())
        );
    }
}
