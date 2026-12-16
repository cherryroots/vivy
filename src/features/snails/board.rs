//! `/snails`: unified Components V2 repost leaderboard & recent catches card.
//!
//! Opens on `This Week` by default (or `All Time` / `Recent` via the optional `tab` option),
//! with tab buttons and an admin-only `🗑 Reset` button right on the card.
//! Backfill controls live in the admin-only `🐌 Snails Backfill` tab inside `/dashboard`.

use anyhow::Context as _;
use chrono::Utc;
use tracing::info;
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::channel::message::component::ButtonStyle;

use super::store::{self, RecentCatch};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, Respond as _, Response, Result, user_error,
};
use crate::util::count;
use crate::util::discord::{
    ChannelId, Draft, GuildId, MessageId, button, buttons, emoji, no_pings, v2_container,
    v2_separator, v2_text,
};

const SNAIL_ACCENT: u32 = 0x2bc4b4;

/// Active tab of the Components V2 `/snails top` card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardTab {
    Week,
    AllTime,
    Recent,
}

impl BoardTab {
    fn key(self) -> &'static str {
        match self {
            Self::Week => "week",
            Self::AllTime => "all",
            Self::Recent => "recent",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "week" => Some(Self::Week),
            "all" => Some(Self::AllTime),
            "recent" => Some(Self::Recent),
            _ => None,
        }
    }
}

/// How many people each list shows.
const TOP: usize = 10;
/// How many snails `/snails recent` shows.
const RECENT: usize = 10;
const WEEK_SECS: i64 = 7 * 24 * 60 * 60;

#[derive(CommandOption, CreateOption, Debug, Clone, Copy)]
pub enum SnailsTabOption {
    #[option(name = "This Week", value = "week")]
    Week,
    #[option(name = "All Time", value = "all")]
    AllTime,
    #[option(name = "Recent", value = "recent")]
    Recent,
}

impl From<SnailsTabOption> for BoardTab {
    fn from(opt: SnailsTabOption) -> Self {
        match opt {
            SnailsTabOption::Week => Self::Week,
            SnailsTabOption::AllTime => Self::AllTime,
            SnailsTabOption::Recent => Self::Recent,
        }
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "snails",
    desc = "Server repost leaderboard and recent snails",
    contexts = "guild"
)]
pub struct SnailsCommand {
    /// Which tab to open (default: This Week)
    tab: Option<SnailsTabOption>,
}

pub fn snails() -> Command {
    Command::slash::<SnailsCommand>(|ctx| Box::pin(run(ctx)))
}

async fn run(ctx: CommandCtx) -> Result<()> {
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?
        .get();
    let SnailsCommand { tab } = ctx.parse()?;
    let initial = tab.map(BoardTab::from).unwrap_or(BoardTab::Week);
    let card = load_tab_card(&ctx.bot, guild, initial).await?;
    ctx.send(card).await?;
    Ok(())
}

/// Handles clicks on `snails:tab:<week|all|recent>` buttons to switch leaderboard tabs in place.
pub async fn handle_tab(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    tab_str: &str,
) -> Result<()> {
    let Some(tab) = BoardTab::parse(tab_str) else {
        return Ok(());
    };
    let Some(guild) = interaction.guild_id else {
        return Ok(());
    };
    let card = load_tab_card(ctx, guild.get(), tab).await?;
    interaction
        .create_response(ctx, Response::UpdateMessage(card))
        .await
}

async fn load_tab_card(ctx: &BotCtx, guild: u64, tab: BoardTab) -> Result<Draft> {
    let body = match tab {
        BoardTab::Week => {
            let week_ago = Utc::now().timestamp() - WEEK_SECS;
            let week = ctx
                .db
                .call(move |conn| Ok(store::top_snailers(conn, guild, week_ago, TOP)?))
                .await?;
            tab_body_week(&week)
        }
        BoardTab::AllTime => {
            let all_time = ctx
                .db
                .call(move |conn| Ok(store::top_snailers(conn, guild, 0, TOP)?))
                .await?;
            tab_body_all_time(&all_time)
        }
        BoardTab::Recent => {
            let guild_id = GuildId::new(guild);
            let candidates = ctx
                .db
                .call(move |conn| {
                    Ok(store::recent_caught_matching(
                        conn,
                        guild,
                        RECENT * 10,
                        |_| true,
                    )?)
                })
                .await?;
            let mut allowed_cache = std::collections::HashMap::<u64, bool>::new();
            let mut catches = Vec::with_capacity(RECENT);
            for catch in candidates {
                for ch in [catch.channel, catch.original.map(|(ch, _)| ch)]
                    .into_iter()
                    .flatten()
                {
                    if let std::collections::hash_map::Entry::Vacant(e) = allowed_cache.entry(ch) {
                        let ok = ctx
                            .allows_async("snails", Some(guild_id), ChannelId::new(ch))
                            .await;
                        e.insert(ok);
                    }
                }
                if recent_catch_allowed(&catch, |ch| {
                    allowed_cache.get(&ch).copied().unwrap_or(false)
                }) {
                    catches.push(catch);
                    if catches.len() >= RECENT {
                        break;
                    }
                }
            }
            tab_body_recent(guild, &catches)
        }
    };
    Ok(board_v2_card(tab, body))
}

fn board_v2_card(active: BoardTab, body: String) -> Draft {
    let tab_btn = |tab: BoardTab, label: &str, icon: &str| {
        let is_active = tab == active;
        button(
            format!("snails:tab:{}", tab.key()),
            label,
            if is_active {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            },
        )
        .emoji(emoji(icon))
        .disabled(is_active)
    };
    let tabs = buttons([
        tab_btn(BoardTab::Week, "This Week", "📅"),
        tab_btn(BoardTab::AllTime, "All Time", "🏆"),
        tab_btn(BoardTab::Recent, "Recent", "🕒"),
        button(
            format!("snails:reset:{}", active.key()),
            "Reset",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🗑")),
    ]);

    let footer = "-# A snail is a link or picture the server had already seen. Counted since Vivy started watching, or since the last reset.";
    Draft::new()
        .v2()
        .components(vec![v2_container(
            Some(SNAIL_ACCENT),
            vec![v2_text(body), v2_text(footer), v2_separator(), tabs],
        )])
        .allowed_mentions(no_pings())
}

fn tab_body_week(week: &[(u64, u64)]) -> String {
    let mut text = String::from("## 🐌 Snail Leaderboard — This Week\n");
    if week.is_empty() {
        text.push_str("No snails caught in the last 7 days.");
    } else {
        text.push_str(list(week).trim_end());
    }
    text
}

fn tab_body_all_time(all_time: &[(u64, u64)]) -> String {
    let mut text = String::from("## 🐌 Snail Leaderboard — All Time\n");
    if all_time.is_empty() {
        text.push_str("No snails caught here yet.");
    } else {
        text.push_str(list(all_time).trim_end());
    }
    text
}

fn tab_body_recent(guild: u64, catches: &[RecentCatch]) -> String {
    if catches.is_empty() {
        return "## 🐌 Recent Snails\nNo snails caught here yet.".to_string();
    }
    format!(
        "## 🐌 Last {}\n{}",
        count(catches.len(), "snail"),
        recent_list(guild, catches).trim_end()
    )
}

/// Whether a caught snail may be shown by `/snails recent`: both its own channel and the
/// original post's channel (when known) must be allowed by `[features.snails]`.
fn recent_catch_allowed(catch: &RecentCatch, allows: impl Fn(u64) -> bool) -> bool {
    catch.channel.is_none_or(&allows) && catch.original.is_none_or(|(ch, _)| allows(ch))
}

/// Handles the admin-only `🗑 Reset` button on the Snails leaderboard card.
pub async fn handle_reset_ask(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    tab_str: &str,
) -> Result<()> {
    if !(ctx.is_admin(interaction.user.id) || ctx.is_owner(interaction.user.id)) {
        return Err(user_error("Only admins can reset the snail leaderboard."));
    }
    let Some(tab) = BoardTab::parse(tab_str) else {
        return Ok(());
    };
    if interaction.guild_id.is_none() {
        return Ok(());
    }
    let msg_id = interaction.message.id.get();
    let confirm = Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(0xED4245),
            vec![
                v2_text(
                    "### ⚠️ Reset Snail Leaderboard?\n\
                     Everyone starts from zero. Saved links and pictures stay, so reposts of older posts still count.",
                ),
                v2_separator(),
                buttons([
                    button(
                        format!("snails:resetok:{}:{msg_id}", tab.key()),
                        "Confirm Reset",
                        ButtonStyle::Danger,
                    )
                    .emoji(emoji("🗑")),
                    button("snails:resetno", "Cancel", ButtonStyle::Secondary),
                ]),
            ],
        )])
        .allowed_mentions(no_pings());
    interaction
        .create_response(ctx, Response::Message(confirm))
        .await
}

/// Commits the confirmed snail leaderboard reset and refreshes the public board card.
pub async fn handle_reset_confirm(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    rest: &str,
) -> Result<()> {
    if !(ctx.is_admin(interaction.user.id) || ctx.is_owner(interaction.user.id)) {
        return Err(user_error("Only admins can reset the snail leaderboard."));
    }
    let Some((tab_str, msg_str)) = rest.split_once(':') else {
        return Err(user_error("That confirmation button is broken."));
    };
    let tab = BoardTab::parse(tab_str).unwrap_or(BoardTab::Week);
    let Some(guild) = interaction.guild_id else {
        return Ok(());
    };
    let guild_id = guild.get();
    let msg_id: Option<MessageId> = msg_str
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .map(MessageId::new);

    let cleared = ctx
        .db
        .call(move |conn| Ok(store::reset_caught(conn, guild_id)?))
        .await?;
    info!(
        guild = guild_id,
        cleared,
        admin = %interaction.user.id,
        "snail leaderboard reset"
    );

    let done = Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(SNAIL_ACCENT),
            vec![v2_text(format!(
                "✅ Reset: cleared {}. Everyone starts from zero. \
                 Saved links and pictures stay, so reposts of older posts still count.",
                count(cleared, "snail")
            ))],
        )])
        .allowed_mentions(no_pings());
    interaction
        .create_response(ctx, Response::UpdateMessage(done))
        .await?;

    if let Some(msg_id) = msg_id
        && let Ok(refreshed) = load_tab_card(ctx, guild_id, tab).await
    {
        let _ = refreshed
            .edit(&ctx.http, interaction.channel_id, msg_id)
            .await;
    }
    Ok(())
}

pub async fn handle_reset_cancel(ctx: &BotCtx, interaction: &ComponentInteraction) -> Result<()> {
    let cancelled = Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(SNAIL_ACCENT),
            vec![v2_text("Reset cancelled.")],
        )])
        .allowed_mentions(no_pings());
    interaction
        .create_response(ctx, Response::UpdateMessage(cancelled))
        .await
}

/// The `/snails recent` list, one line per snail, newest first.
fn recent_list(guild: u64, catches: &[RecentCatch]) -> String {
    let mut text = String::new();
    for (n, c) in catches.iter().enumerate() {
        // Masked links keep each line short on a phone.
        let message = match c.channel {
            Some(channel) => format!(
                "[message](https://discord.com/channels/{guild}/{channel}/{}) in <#{channel}>",
                c.message
            ),
            None => "message deleted".to_string(),
        };
        let original = match c.original {
            Some((channel, id)) => {
                format!(", [first post](https://discord.com/channels/{guild}/{channel}/{id})")
            }
            None => String::new(),
        };
        text.push_str(&format!(
            "{}. <t:{}:R> <@{}>: {message}{original}\n",
            n + 1,
            c.at,
            c.author
        ));
    }
    text
}

fn list(rows: &[(u64, u64)]) -> String {
    if rows.is_empty() {
        return "Nobody yet.\n".to_string();
    }
    let mut text = String::new();
    for (n, (user, count)) in rows.iter().enumerate() {
        // Medals for the top three, then plain numbers (a small square glyph is blank on some
        // phone fonts).
        let place = match n {
            0 => "🥇".to_string(),
            1 => "🥈".to_string(),
            2 => "🥉".to_string(),
            _ => format!("{}.", n + 1),
        };
        let snails = if *count == 1 { "snail" } else { "snails" };
        text.push_str(&format!("{place} <@{user}>: {count} {snails}\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_is_flat_with_optional_tab() {
        let snails = snails().definition;
        let names: Vec<&str> = snails.options.iter().map(|c| c.name.as_ref()).collect();
        assert_eq!(snails.name, "snails");
        assert_eq!(names, ["tab"]);
        assert!(twilight_validate::command::command(&snails).is_ok());
    }

    #[test]
    fn board_v2_tabs_and_bodies() {
        use twilight_model::channel::message::MessageFlags;

        assert!(tab_body_week(&[]).contains("No snails caught in the last 7 days"));
        let all = tab_body_all_time(&[(7, 3), (8, 1)]);
        assert!(all.contains("🥇 <@7>: 3 snails\n🥈 <@8>: 1 snail"), "{all}");

        let card = board_v2_card(BoardTab::Week, tab_body_week(&[(7, 2)]));
        assert!(
            card.flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        let j = serde_json::to_value(card.components.unwrap()).unwrap();
        let tabs = j[0]["components"][3]["components"].as_array().unwrap();
        assert_eq!(tabs.len(), 4);
        assert_eq!(tabs[0]["label"], "This Week");
        assert_eq!(tabs[0]["disabled"], true);
        assert_eq!(tabs[1]["label"], "All Time");
        assert!(!tabs[1]["disabled"].as_bool().unwrap_or(false));
        assert_eq!(tabs[2]["label"], "Recent");
        assert!(!tabs[2]["disabled"].as_bool().unwrap_or(false));
        assert_eq!(tabs[3]["label"], "Reset");
        assert_eq!(tabs[3]["custom_id"], "snails:reset:week");

        assert_eq!(BoardTab::parse("week"), Some(BoardTab::Week));
        assert_eq!(BoardTab::parse("all"), Some(BoardTab::AllTime));
        assert_eq!(BoardTab::parse("recent"), Some(BoardTab::Recent));
        assert_eq!(BoardTab::parse("other"), None);
    }

    #[test]
    fn recent_text() {
        let catches = [
            RecentCatch {
                message: 11,
                channel: Some(20),
                author: 7,
                at: 3000,
                original: Some((10, 1)),
            },
            RecentCatch {
                message: 5,
                channel: None,
                author: 8,
                at: 2000,
                original: None,
            },
        ];
        let text = recent_list(4, &catches);
        assert_eq!(
            text,
            "1. <t:3000:R> <@7>: [message](https://discord.com/channels/4/20/11) in <#20>, \
             [first post](https://discord.com/channels/4/10/1)\n\
             2. <t:2000:R> <@8>: message deleted\n"
        );
        // Ten of the longest lines (snowflake ids) fit in an embed's description.
        let big = RecentCatch {
            message: u64::MAX,
            channel: Some(u64::MAX),
            author: u64::MAX,
            at: 1_800_000_000,
            original: Some((u64::MAX, u64::MAX)),
        };
        let text = recent_list(u64::MAX, &vec![big; RECENT]);
        assert!(text.chars().count() < 4096, "{}", text.chars().count());
    }

    #[test]
    fn recent_hides_denied_channels() {
        let config = crate::Config::parse(
            r#"
            [features.snails]
            deny_channels = [20]
            "#,
        )
        .unwrap();
        let gate = config.gate("snails");
        let allows = |ch| gate.allows(Some(GuildId::new(1)), ChannelId::new(ch), None);

        let allowed = RecentCatch {
            message: 1,
            channel: Some(10),
            author: 7,
            at: 100,
            original: Some((11, 2)),
        };
        let denied_msg = RecentCatch {
            channel: Some(20),
            ..allowed.clone()
        };
        let denied_orig = RecentCatch {
            original: Some((20, 2)),
            ..allowed.clone()
        };
        let deleted_msg = RecentCatch {
            channel: None,
            original: None,
            ..allowed.clone()
        };

        assert!(recent_catch_allowed(&allowed, allows));
        assert!(!recent_catch_allowed(&denied_msg, allows));
        assert!(!recent_catch_allowed(&denied_orig, allows));
        assert!(recent_catch_allowed(&deleted_msg, allows));
    }
}
