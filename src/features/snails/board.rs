//! `/snails`: unified Components V2 repost leaderboard & recent catches card.
//!
//! Opens on `This Week` by default (or `All Time` / `Recent` via the optional `tab` option),
//! with optional `user:` filtering and Prev/Next pagination.
//! Backfill and leaderboard reset controls live in the admin-only `🐌 Snails Backfill` tab inside `/dashboard`.

use anyhow::Context as _;
use chrono::Utc;
use serde_json::{Value, json};
use tracing::info;
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::channel::message::component::ButtonStyle;
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use super::store::{self, RecentCatch};
use crate::ai::ToolDef;
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, Respond as _, Response, Result, user_error,
};
use crate::util::count;
use crate::util::discord::{
    ChannelId, Draft, GuildId, MessageId, button, buttons, emoji, no_pings, v2_container,
    v2_separator, v2_text,
};

pub const LEADERBOARD_TOOL: &str = "get_snails_leaderboard";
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
    /// Filter stats and recent snails to one member
    user: Option<Id<UserMarker>>,
}

pub fn snails() -> Command {
    Command::slash::<SnailsCommand>(|ctx| Box::pin(run(ctx)))
}

async fn run(ctx: CommandCtx) -> Result<()> {
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?
        .get();
    let SnailsCommand { tab, user } = ctx.parse()?;
    let initial = tab.map(BoardTab::from).unwrap_or(BoardTab::Week);
    let user_filter = user.map(Id::get);
    // Defer before loading so async channel-gate checks on `Recent` never hit Discord's 3s limit.
    ctx.defer().await?;
    let card = load_tab_card(&ctx.bot, guild, initial, 0, user_filter).await?;
    ctx.send(card).await?;
    Ok(())
}

/// Parses `tab[:page[:user_id]]` (backwards-compatible with legacy `tab`-only buttons).
fn parse_tab_action(raw: &str) -> Option<(BoardTab, usize, Option<u64>)> {
    let mut parts = raw.split(':');
    let tab = BoardTab::parse(parts.next()?)?;
    let page = match parts.next() {
        Some(p) => p.parse::<usize>().ok()?,
        None => 0,
    };
    let user_filter = match parts.next() {
        Some(u) => {
            let id = u.parse::<u64>().ok()?;
            (id > 0).then_some(id)
        }
        None => None,
    };
    Some((tab, page, user_filter))
}

fn tab_custom_id(tab: BoardTab, page: usize, user_filter: Option<u64>) -> String {
    format!(
        "snails:tab:{}:{page}:{}",
        tab.key(),
        user_filter.unwrap_or(0)
    )
}

/// Handles clicks on `snails:tab:<week|all|recent>[:<page>:<user>]` buttons to switch tabs/pages in place.
pub async fn handle_tab(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    tab_str: &str,
) -> Result<()> {
    let Some((tab, page, user_filter)) = parse_tab_action(tab_str) else {
        return Ok(());
    };
    let Some(guild) = interaction.guild_id else {
        return Ok(());
    };
    interaction.defer(ctx).await?;
    let card = load_tab_card(ctx, guild.get(), tab, page, user_filter).await?;
    interaction.edit_response(ctx, card).await?;
    Ok(())
}

async fn load_tab_card(
    ctx: &BotCtx,
    guild: u64,
    tab: BoardTab,
    page: usize,
    user_filter: Option<u64>,
) -> Result<Draft> {
    let (body, has_next) = match tab {
        BoardTab::Week | BoardTab::AllTime => {
            let since = if tab == BoardTab::Week {
                Utc::now().timestamp() - WEEK_SECS
            } else {
                0
            };
            if let Some(uid) = user_filter {
                let all = ctx
                    .db
                    .call(move |conn| Ok(store::top_snailers(conn, guild, since, 1000)?))
                    .await?;
                let total = all.len();
                let found = all
                    .iter()
                    .enumerate()
                    .find(|(_, (u, _))| *u == uid)
                    .map(|(idx, &(_, n))| (idx + 1, n));
                let title = if tab == BoardTab::Week {
                    "## 🐌 Snail Stats — This Week"
                } else {
                    "## 🐌 Snail Stats — All Time"
                };
                let body = match found {
                    Some((rank, n)) => format!(
                        "{title}\n<@{uid}>: **{}** (Rank **#{rank}** of {total})",
                        count(n as usize, "snail"),
                    ),
                    None => format!(
                        "{title}\n<@{uid}> has 0 snails caught{}.",
                        if tab == BoardTab::Week {
                            " in the last 7 days"
                        } else {
                            " here yet"
                        }
                    ),
                };
                (body, false)
            } else {
                let fetch = (page + 1).saturating_mul(TOP).saturating_add(1);
                let rows = ctx
                    .db
                    .call(move |conn| Ok(store::top_snailers(conn, guild, since, fetch)?))
                    .await?;
                let start = page.saturating_mul(TOP);
                let slice = if start < rows.len() {
                    &rows[start..rows.len().min(start + TOP)]
                } else {
                    &[]
                };
                let has_next = rows.len() > start + TOP;
                let body = if tab == BoardTab::Week {
                    tab_body_week_page(slice, start)
                } else {
                    tab_body_all_time_page(slice, start)
                };
                (body, has_next)
            }
        }
        BoardTab::Recent => {
            let guild_id = GuildId::new(guild);
            let needed = (page + 1).saturating_mul(RECENT).saturating_add(1);
            let fetch = needed.saturating_mul(10).min(1000);
            let candidates = ctx
                .db
                .call(move |conn| {
                    Ok(store::recent_caught_matching(conn, guild, fetch, |c| {
                        user_filter.is_none_or(|uid| c.author == uid)
                    })?)
                })
                .await?;
            let mut allowed_cache = std::collections::HashMap::<u64, bool>::new();
            let mut catches = Vec::with_capacity(needed);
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
                    if catches.len() >= needed {
                        break;
                    }
                }
            }
            let start = page.saturating_mul(RECENT);
            let slice = if start < catches.len() {
                &catches[start..catches.len().min(start + RECENT)]
            } else {
                &[]
            };
            let has_next = catches.len() > start + RECENT;
            (
                tab_body_recent_page(guild, slice, start, user_filter),
                has_next,
            )
        }
    };
    Ok(board_v2_card(tab, body, page, has_next, user_filter))
}

fn board_v2_card(
    active: BoardTab,
    body: String,
    page: usize,
    has_next: bool,
    user_filter: Option<u64>,
) -> Draft {
    let tab_btn = |tab: BoardTab, label: &str, icon: &str| {
        let is_active = tab == active && page == 0;
        button(
            tab_custom_id(tab, 0, user_filter),
            label,
            if tab == active {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            },
        )
        .emoji(emoji(icon))
        .disabled(is_active)
    };
    let mut tab_row = vec![
        tab_btn(BoardTab::Week, "This Week", "📅"),
        tab_btn(BoardTab::AllTime, "All Time", "🏆"),
        tab_btn(BoardTab::Recent, "Recent", "🕒"),
    ];
    if user_filter.is_some() {
        tab_row.push(
            button(
                tab_custom_id(active, 0, None),
                "All Members",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("👥")),
        );
    }

    let mut children = vec![
        v2_text(body),
        v2_text(
            "-# A snail is a link or picture the server had already seen. Counted since Vivy started watching, or since the last reset.",
        ),
        v2_separator(),
        buttons(tab_row),
    ];

    if page > 0 || has_next {
        let prev = button(
            tab_custom_id(active, page.saturating_sub(1), user_filter),
            "Prev",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬅️"))
        .disabled(page == 0);
        let page_indicator = button(
            format!("snails:page_noop:{page}"),
            format!("Page {}", page + 1),
            ButtonStyle::Secondary,
        )
        .disabled(true);
        let next = button(
            tab_custom_id(active, page + 1, user_filter),
            "Next",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("➡️"))
        .disabled(!has_next);
        children.push(buttons([prev, page_indicator, next]));
    }

    Draft::new()
        .v2()
        .components(vec![v2_container(Some(SNAIL_ACCENT), children)])
        .allowed_mentions(no_pings())
}

#[cfg(test)]
fn tab_body_week(week: &[(u64, u64)]) -> String {
    tab_body_week_page(week, 0)
}

fn tab_body_week_page(week: &[(u64, u64)], start: usize) -> String {
    let mut text = String::from("## 🐌 Snail Leaderboard — This Week\n");
    if week.is_empty() {
        if start == 0 {
            text.push_str("No snails caught in the last 7 days.");
        } else {
            text.push_str("No more entries on this page.");
        }
    } else {
        text.push_str(list_from(week, start).trim_end());
    }
    text
}

#[cfg(test)]
fn tab_body_all_time(all_time: &[(u64, u64)]) -> String {
    tab_body_all_time_page(all_time, 0)
}

fn tab_body_all_time_page(all_time: &[(u64, u64)], start: usize) -> String {
    let mut text = String::from("## 🐌 Snail Leaderboard — All Time\n");
    if all_time.is_empty() {
        if start == 0 {
            text.push_str("No snails caught here yet.");
        } else {
            text.push_str("No more entries on this page.");
        }
    } else {
        text.push_str(list_from(all_time, start).trim_end());
    }
    text
}

fn tab_body_recent_page(
    guild: u64,
    catches: &[RecentCatch],
    start: usize,
    user_filter: Option<u64>,
) -> String {
    let header = match user_filter {
        Some(uid) => format!("## 🐌 Recent Snails — <@{uid}>"),
        None => "## 🐌 Recent Snails".to_string(),
    };
    if catches.is_empty() {
        let empty = if start == 0 {
            "No snails caught here yet."
        } else {
            "No more snails on this page."
        };
        return format!("{header}\n{empty}");
    }
    format!(
        "{header}\n{}",
        recent_list_from(guild, catches, start).trim_end()
    )
}

/// Deferred read-only chat tool definition for checking the server's snail leaderboard.
pub fn leaderboard_tool_def() -> ToolDef {
    ToolDef {
        name: LEADERBOARD_TOOL,
        description: "Check the server's repost (snail) leaderboard or recent snails (read-only). Use when someone asks who posts the most reposts/snails or asks for recent caught snails.",
        parameters: json!({
            "type": "object",
            "properties": {
                "tab": {
                    "type": "string",
                    "enum": ["week", "all", "recent"],
                    "description": "Which view to read: \"week\" (last 7 days, default), \"all\" (all time), or \"recent\" (latest caught reposts)."
                },
                "user_id": {
                    "type": "string",
                    "description": "Optional Discord user ID to check one member's snail count/rank or recent snails."
                },
                "limit": {
                    "type": "integer",
                    "description": "How many entries to include (1 to 20, default 10)."
                }
            }
        }),
    }
}

/// Runs the read-only `get_snails_leaderboard` chat tool.
pub async fn run_leaderboard_tool(ctx: &BotCtx, guild: GuildId, args: &Value) -> Result<String> {
    let tab = args
        .get("tab")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .and_then(|s| BoardTab::parse(&s))
        .unwrap_or(BoardTab::Week);
    let user_filter = match args.get("user_id").and_then(Value::as_str).map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            let id = raw
                .trim_start_matches("<@")
                .trim_start_matches('!')
                .trim_end_matches('>')
                .parse::<u64>()
                .map_err(|_| user_error("`user_id` must be a numeric Discord user ID."))?;
            Some(id)
        }
        _ => None,
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(TOP as u64)
        .clamp(1, 20) as usize;
    let g = guild.get();

    match tab {
        BoardTab::Week | BoardTab::AllTime => {
            let since = if tab == BoardTab::Week {
                Utc::now().timestamp() - WEEK_SECS
            } else {
                0
            };
            if let Some(uid) = user_filter {
                let all = ctx
                    .db
                    .call(move |conn| Ok(store::top_snailers(conn, g, since, 1000)?))
                    .await?;
                let total = all.len();
                let found = all
                    .iter()
                    .enumerate()
                    .find(|(_, (u, _))| *u == uid)
                    .map(|(idx, &(_, n))| (idx + 1, n));
                let scope = if tab == BoardTab::Week {
                    "this week"
                } else {
                    "all time"
                };
                Ok(match found {
                    Some((rank, n)) => format!(
                        "<@{uid}> has {} ({scope}, rank #{rank} of {total}).",
                        count(n as usize, "snail")
                    ),
                    None => format!("<@{uid}> has 0 snails ({scope})."),
                })
            } else {
                let rows = ctx
                    .db
                    .call(move |conn| Ok(store::top_snailers(conn, g, since, limit)?))
                    .await?;
                Ok(if tab == BoardTab::Week {
                    tab_body_week_page(&rows, 0)
                } else {
                    tab_body_all_time_page(&rows, 0)
                })
            }
        }
        BoardTab::Recent => {
            let fetch = limit.saturating_mul(10).min(500);
            let candidates = ctx
                .db
                .call(move |conn| {
                    Ok(store::recent_caught_matching(conn, g, fetch, |c| {
                        user_filter.is_none_or(|uid| c.author == uid)
                    })?)
                })
                .await?;
            let mut allowed_cache = std::collections::HashMap::<u64, bool>::new();
            let mut catches = Vec::with_capacity(limit);
            for catch in candidates {
                for ch in [catch.channel, catch.original.map(|(ch, _)| ch)]
                    .into_iter()
                    .flatten()
                {
                    if let std::collections::hash_map::Entry::Vacant(e) = allowed_cache.entry(ch) {
                        let ok = ctx
                            .allows_async("snails", Some(guild), ChannelId::new(ch))
                            .await;
                        e.insert(ok);
                    }
                }
                if recent_catch_allowed(&catch, |ch| {
                    allowed_cache.get(&ch).copied().unwrap_or(false)
                }) {
                    catches.push(catch);
                    if catches.len() >= limit {
                        break;
                    }
                }
            }
            Ok(tab_body_recent_page(g, &catches, 0, user_filter))
        }
    }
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
                    .emoji(emoji("🗑️")),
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
        && let Ok(refreshed) = load_tab_card(ctx, guild_id, tab, 0, None).await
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
#[cfg(test)]
fn recent_list(guild: u64, catches: &[RecentCatch]) -> String {
    recent_list_from(guild, catches, 0)
}

fn recent_list_from(guild: u64, catches: &[RecentCatch], start: usize) -> String {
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
            start + n + 1,
            c.at,
            c.author
        ));
    }
    text
}

fn list_from(rows: &[(u64, u64)], start: usize) -> String {
    if rows.is_empty() {
        return "Nobody yet.\n".to_string();
    }
    let mut text = String::new();
    for (n, (user, count)) in rows.iter().enumerate() {
        let rank = start + n;
        // Medals for the top three, then plain numbers (a small square glyph is blank on some
        // phone fonts).
        let place = match rank {
            0 => "🥇".to_string(),
            1 => "🥈".to_string(),
            2 => "🥉".to_string(),
            _ => format!("{}.", rank + 1),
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
    fn command_is_flat_with_optional_tab_and_user() {
        let snails = snails().definition;
        let names: Vec<&str> = snails.options.iter().map(|c| c.name.as_ref()).collect();
        assert_eq!(snails.name, "snails");
        assert_eq!(names, ["tab", "user"]);
        assert!(twilight_validate::command::command(&snails).is_ok());
    }

    #[test]
    fn board_v2_tabs_pagination_and_bodies() {
        use twilight_model::channel::message::MessageFlags;

        assert!(tab_body_week(&[]).contains("No snails caught in the last 7 days"));
        let all = tab_body_all_time(&[(7, 3), (8, 1)]);
        assert!(all.contains("🥇 <@7>: 3 snails\n🥈 <@8>: 1 snail"), "{all}");

        // Public card has 3 tabs and omits the admin-only Reset button (moved to /dashboard).
        let card = board_v2_card(BoardTab::Week, tab_body_week(&[(7, 2)]), 0, false, None);
        assert!(
            card.flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        let j = serde_json::to_value(card.components.unwrap()).unwrap();
        let tabs = j[0]["components"][3]["components"].as_array().unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0]["label"], "This Week");
        assert_eq!(tabs[0]["disabled"], true);
        assert_eq!(tabs[1]["label"], "All Time");
        assert!(!tabs[1]["disabled"].as_bool().unwrap_or(false));
        assert_eq!(tabs[2]["label"], "Recent");
        assert!(!tabs[2]["disabled"].as_bool().unwrap_or(false));

        // Pagination row appears when `has_next` or `page > 0`; filter button appears when filtered.
        let paged = board_v2_card(BoardTab::Recent, "Recent".into(), 1, true, Some(99));
        let pj = serde_json::to_value(paged.components.unwrap()).unwrap();
        assert_eq!(
            pj[0]["components"][3]["components"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            pj[0]["components"][3]["components"][3]["label"],
            "All Members"
        );
        let nav = pj[0]["components"][4]["components"].as_array().unwrap();
        assert_eq!(nav.len(), 3);
        assert_eq!(nav[0]["label"], "Prev");
        assert_eq!(nav[1]["label"], "Page 2");
        assert_eq!(nav[2]["label"], "Next");

        assert_eq!(parse_tab_action("week"), Some((BoardTab::Week, 0, None)));
        assert_eq!(
            parse_tab_action("recent:2:99"),
            Some((BoardTab::Recent, 2, Some(99)))
        );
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
