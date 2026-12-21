//! Games: the `/games` command and the games under it. Discord gives a command's
//! subcommands to one handler, so the games share this feature, and its settings and gate
//! (`[features.games]`).
//!
//! - `who_said_it/`: `/games whosaidit`, guessing who wrote old messages from the server
//! - `hunger_games/`: `/games hungergames`, a battle royale between members that Vivy writes,
//!   and `/games leaderboard`, its wins and kills
//! - `jenga/`: `/games jenga`, 3D MuJoCo persistent wooden Jenga tower (Components V2)
//! - `connect4/`: `/games connect4`, 7×6 Connect 4 (vs Vivy AI or 1v1 PvP, Components V2)
//! - `sources.rs`: which channels games may take quotes from
//! - `quotes.rs`: reading channel history and cleaning messages into quotes
//!
//! Each game's buttons start with `games:<game>:`, and `on_component` hands a press to its
//! game.

pub mod connect4;
mod hunger_games;
pub mod jenga;
pub mod quotes;
mod sources;
pub mod who_said_it;

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Deserialize;
use serde_json::{Value, json};
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::channel::message::component::ButtonStyle;
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use crate::ai::{ToolConcurrency, ToolDef};
use crate::core::{
    Asker, BotCtx, Command, CommandCtx, ComponentInteraction, Feature, Respond as _, Response,
    Result, user_error,
};
use crate::util::count;
use crate::util::discord::{
    Draft, MessageId, button, buttons, emoji, no_pings, v2_container, v2_separator, v2_text,
};

const LEADERBOARD_TOOL: &str = "get_game_leaderboard";
const LEADERBOARD_TOP: usize = 10;

/// All SQL migrations owned by the `games` feature.
/// Migrations 1–4 belong to Hunger Games (shipped; never edit); migration 5 adds Connect 4
/// stats; migration 6 adds Jenga stats; migration 7 adds Who Said It? stats; migration 8
/// indexes Hunger Games kill victims for nemesis lookups.
const MIGRATIONS: &[&str] = &[
    hunger_games::MIGRATIONS[0],
    hunger_games::MIGRATIONS[1],
    hunger_games::MIGRATIONS[2],
    hunger_games::MIGRATIONS[3],
    connect4::MIGRATION,
    jenga::MIGRATION,
    who_said_it::MIGRATION,
    "CREATE INDEX IF NOT EXISTS games_hunger_kills_victim ON games_hunger_kills (victim_id);",
];

/// `[features.games]` settings: one table per game.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `[features.games.who_said_it]`
    pub who_said_it: who_said_it::Settings,
    /// `[features.games.hunger_games]`
    pub hunger_games: hunger_games::Settings,
    /// `[features.games.jenga]`
    pub jenga: jenga::Settings,
}

pub struct Games;

#[async_trait]
impl Feature for Games {
    fn name(&self) -> &'static str {
        "games"
    }

    fn commands(&self) -> Vec<Command> {
        vec![games()]
    }

    fn migrations(&self) -> &'static [&'static str] {
        MIGRATIONS
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<crate::core::Stat>> {
        let (hg, c4, jenga, wsi): (i64, i64, i64, i64) = ctx
            .db
            .read(|conn| {
                let hg: i64 =
                    conn.query_row("SELECT count(*) FROM games_hunger_games", [], |r| r.get(0))?;
                let c4: i64 =
                    conn.query_row("SELECT count(*) FROM games_connect4_matches", [], |r| {
                        r.get(0)
                    })?;
                let jenga: i64 =
                    conn.query_row("SELECT count(*) FROM games_jenga_matches", [], |r| r.get(0))?;
                let wsi: i64 =
                    conn.query_row("SELECT count(*) FROM games_who_said_it_matches", [], |r| {
                        r.get(0)
                    })?;
                Ok((hg, c4, jenga, wsi))
            })
            .await?;
        let total = hg + c4 + jenga + wsi;
        Ok(vec![
            crate::core::Stat::new("Matches", total),
            crate::core::Stat::new(
                "Breakdown",
                format!("HG {hg} · C4 {c4} · Jenga {jenga} · WSI {wsi}"),
            ),
        ])
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef {
            name: LEADERBOARD_TOOL,
            description: "Check the server's game leaderboard or one member's stats for Hunger Games, Connect 4, Jenga, or Who Said It? (read-only). Use when someone asks about game rankings, wins, kills, or server records.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "game": {
                        "type": "string",
                        "enum": ["hungergames", "connect4", "jenga", "whosaidit", "all"],
                        "description": "Which game's leaderboard to read (default: \"all\" for a summary across all four games)."
                    },
                    "user_id": {
                        "type": "string",
                        "description": "Optional Discord user ID to check one member's personal stats instead of the server leaderboard."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "How many top players to include (1 to 20, default 10)."
                    }
                }
            }),
        }]
    }

    fn tool_status(&self, tool: &str, _args: &Value) -> Option<&'static str> {
        (tool == LEADERBOARD_TOOL).then_some("🏆 Checking game leaderboard…")
    }

    fn tool_concurrency(&self, tool: &str, _args: &Value) -> ToolConcurrency {
        if tool == LEADERBOARD_TOOL {
            ToolConcurrency::ReadOnly
        } else {
            ToolConcurrency::Mutating
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<String> {
        if name != LEADERBOARD_TOOL {
            anyhow::bail!("games has no tool named {name}");
        }
        let Some(guild) = asker.guild else {
            return Err(user_error("Game leaderboards are only tracked in servers."));
        };
        let game = args
            .get("game")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "all".to_string());
        let target_user = match args.get("user_id").and_then(Value::as_str).map(str::trim) {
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
            .unwrap_or(LEADERBOARD_TOP as u64)
            .clamp(1, 20) as usize;
        let guild_id = guild.get();
        let caller = asker.user.get();

        ctx.db
            .read(move |conn| {
                Ok(run_leaderboard_tool_query(
                    conn,
                    guild_id,
                    caller,
                    &game,
                    target_user,
                    limit,
                )?)
            })
            .await
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if let Some(tab_str) = action.strip_prefix("lb:") {
            return handle_leaderboard_tab(ctx, interaction, tab_str).await;
        }
        if let Some(tab_str) = action.strip_prefix("lbreset:") {
            return handle_leaderboard_reset_ask(ctx, interaction, tab_str).await;
        }
        if let Some(rest) = action.strip_prefix("lbresetok:") {
            return handle_leaderboard_reset_confirm(ctx, interaction, rest).await;
        }
        if action == "lbresetno" {
            return handle_leaderboard_reset_cancel(ctx, interaction).await;
        }
        if let Some(action) = action.strip_prefix("who_said_it:") {
            return who_said_it::on_component(ctx, interaction, action).await;
        }
        if action.starts_with("hunger:") {
            return hunger_games::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("jenga:") {
            return jenga::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("c4:") {
            return connect4::on_component(ctx, interaction, action).await;
        }
        Ok(())
    }
}

/// Active tab of the unified Components V2 `/games leaderboard` card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaderboardTab {
    HungerGames,
    Connect4,
    Jenga,
    WhoSaidIt,
    MyStats,
}

impl LeaderboardTab {
    fn key(self) -> &'static str {
        match self {
            Self::HungerGames => "hg",
            Self::Connect4 => "c4",
            Self::Jenga => "jenga",
            Self::WhoSaidIt => "wsi",
            Self::MyStats => "me",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "hg" => Some(Self::HungerGames),
            "c4" => Some(Self::Connect4),
            "jenga" => Some(Self::Jenga),
            "wsi" => Some(Self::WhoSaidIt),
            "me" => Some(Self::MyStats),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::HungerGames => "Hunger Games",
            Self::Connect4 => "Connect 4",
            Self::Jenga => "Jenga",
            Self::WhoSaidIt => "Who Said It?",
            Self::MyStats => "My Stats",
        }
    }
}

/// Consistent 🥇🥈🥉 medals for the top 3 ranks, numeric `4.`+ below.
pub(crate) fn rank_badge(index: usize) -> String {
    match index {
        0 => "🥇".to_string(),
        1 => "🥈".to_string(),
        2 => "🥉".to_string(),
        n => format!("{}.", n + 1),
    }
}

/// Builds the unified tabbed Components V2 `/games leaderboard` card.
/// `show_reset` adds an admin-only `Reset` row below the tabs when viewing a game leaderboard.
pub(crate) fn leaderboard_v2_card(
    active: LeaderboardTab,
    body: String,
    footer: Option<String>,
    show_reset: bool,
) -> Draft {
    let mut children = vec![v2_text(body)];
    if let Some(foot) = footer
        && !foot.is_empty()
    {
        children.push(v2_text(format!("-# {foot}")));
    }
    children.push(v2_separator());

    let tab_btn = |tab: LeaderboardTab, label: &str, icon: &str| {
        let is_active = tab == active;
        let style = if is_active {
            ButtonStyle::Primary
        } else {
            ButtonStyle::Secondary
        };
        // Keep `My Stats` always clickable since it replies ephemerally with the clicker's stats.
        let disabled = is_active && tab != LeaderboardTab::MyStats;
        button(format!("games:lb:{}", tab.key()), label, style)
            .emoji(emoji(icon))
            .disabled(disabled)
    };
    let tabs_row = vec![
        tab_btn(LeaderboardTab::HungerGames, "Hunger Games", "🏹"),
        tab_btn(LeaderboardTab::Connect4, "Connect 4", "🔴"),
        tab_btn(LeaderboardTab::Jenga, "Jenga", "🧱"),
        tab_btn(LeaderboardTab::WhoSaidIt, "Who Said It?", "🗨️"),
        tab_btn(LeaderboardTab::MyStats, "My Stats", "👤"),
    ];
    children.push(buttons(tabs_row));

    if show_reset && active != LeaderboardTab::MyStats {
        children.push(buttons([button(
            format!("games:lbreset:{}", active.key()),
            format!("Reset {}", active.label()),
            ButtonStyle::Danger,
        )
        .emoji(emoji("🗑️"))]));
    }

    Draft::new()
        .v2()
        .components(vec![v2_container(Some(COLOR), children)])
        .allowed_mentions(no_pings())
}

async fn handle_leaderboard_tab(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    tab_str: &str,
) -> Result<()> {
    let Some(tab) = LeaderboardTab::parse(tab_str) else {
        return Ok(());
    };
    let Some(guild) = interaction.guild_id else {
        return Ok(());
    };
    let guild_id = guild.get();
    let caller = interaction.user.id.get();

    // `My Stats` replies ephemerally so clicking it never clobbers the shared public leaderboard.
    if tab == LeaderboardTab::MyStats {
        let body = ctx
            .db
            .read(move |conn| Ok(load_all_member_stats(conn, guild_id, caller)?))
            .await?;
        let reply = Draft::new()
            .v2()
            .ephemeral()
            .components(vec![v2_container(Some(COLOR), vec![v2_text(body)])])
            .allowed_mentions(no_pings());
        return interaction
            .create_response(ctx, Response::Message(reply))
            .await;
    }

    let show_reset = ctx.can_admin(interaction.user.id);
    let card = ctx
        .db
        .read(move |conn| {
            let (body, footer) = match tab {
                LeaderboardTab::HungerGames => {
                    let (b, f) = load_hunger_games_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::Connect4 => {
                    let (b, f) =
                        connect4::stats::load_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::Jenga => {
                    let (b, f) = jenga::stats::load_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::WhoSaidIt => {
                    let (b, f) =
                        who_said_it::stats::load_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::MyStats => unreachable!(),
            };
            Ok(leaderboard_v2_card(tab, body, footer, show_reset))
        })
        .await?;

    interaction
        .create_response(ctx, Response::UpdateMessage(card))
        .await
}

async fn handle_leaderboard_reset_ask(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    tab_str: &str,
) -> Result<()> {
    if !(ctx.is_admin(interaction.user.id) || ctx.is_owner(interaction.user.id)) {
        return Err(user_error("Only admins can reset game leaderboards."));
    }
    let Some(tab) = LeaderboardTab::parse(tab_str).filter(|&t| t != LeaderboardTab::MyStats) else {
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
                v2_text(format!(
                    "### ⚠️ Reset {} Leaderboard?\nEveryone's stats for this server will start from zero.",
                    tab.label()
                )),
                v2_separator(),
                buttons([
                    button(
                        format!("games:lbresetok:{}:{msg_id}", tab.key()),
                        format!("Confirm Reset ({})", tab.label()),
                        ButtonStyle::Danger,
                    )
                    .emoji(emoji("🗑️")),
                    button("games:lbresetno", "Cancel", ButtonStyle::Secondary),
                ]),
            ],
        )])
        .allowed_mentions(no_pings());
    interaction
        .create_response(ctx, Response::Message(confirm))
        .await
}

async fn handle_leaderboard_reset_confirm(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    rest: &str,
) -> Result<()> {
    if !(ctx.is_admin(interaction.user.id) || ctx.is_owner(interaction.user.id)) {
        return Err(user_error("Only admins can reset game leaderboards."));
    }
    let Some((tab_str, msg_str)) = rest.split_once(':') else {
        return Err(user_error("That confirmation button is broken."));
    };
    let Some(tab) = LeaderboardTab::parse(tab_str).filter(|&t| t != LeaderboardTab::MyStats) else {
        return Err(user_error("That confirmation button is broken."));
    };
    let Some(guild) = interaction.guild_id else {
        return Ok(());
    };
    let msg_id: Option<MessageId> = msg_str
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .map(MessageId::new);
    let guild_id = guild.get();
    let caller = interaction.user.id.get();

    let (cleared, refreshed_card) = ctx
        .db
        .call(move |conn| {
            let cleared = match tab {
                LeaderboardTab::HungerGames => hunger_games::reset_stats(conn, guild_id)?,
                LeaderboardTab::Connect4 => connect4::stats::reset(conn, guild_id)?,
                LeaderboardTab::Jenga => jenga::stats::reset(conn, guild_id)?,
                LeaderboardTab::WhoSaidIt => who_said_it::stats::reset(conn, guild_id)?,
                LeaderboardTab::MyStats => 0,
            };
            let (body, footer) = match tab {
                LeaderboardTab::HungerGames => {
                    let (b, f) = load_hunger_games_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::Connect4 => {
                    let (b, f) =
                        connect4::stats::load_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::Jenga => {
                    let (b, f) = jenga::stats::load_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::WhoSaidIt => {
                    let (b, f) =
                        who_said_it::stats::load_board(conn, guild_id, caller, LEADERBOARD_TOP)?;
                    (b, Some(f))
                }
                LeaderboardTab::MyStats => (load_all_member_stats(conn, guild_id, caller)?, None),
            };
            Ok((cleared, leaderboard_v2_card(tab, body, footer, true)))
        })
        .await?;

    let noun = if tab == LeaderboardTab::Jenga {
        "saved tower"
    } else {
        "saved game"
    };
    tracing::info!(
        guild = guild_id,
        game = tab.label(),
        cleared,
        admin = %interaction.user.id,
        "game leaderboard reset"
    );

    let done = Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(COLOR),
            vec![v2_text(format!(
                "✅ Reset the **{}** leaderboard (cleared {}). Everyone starts from zero.",
                tab.label(),
                count(cleared, noun),
            ))],
        )])
        .allowed_mentions(no_pings());
    interaction
        .create_response(ctx, Response::UpdateMessage(done))
        .await?;

    if let Some(msg_id) = msg_id {
        let _ = refreshed_card
            .edit(&ctx.http, interaction.channel_id, msg_id)
            .await;
    }
    Ok(())
}

async fn handle_leaderboard_reset_cancel(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
) -> Result<()> {
    let cancelled = Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(COLOR),
            vec![v2_text("Reset cancelled.")],
        )])
        .allowed_mentions(no_pings());
    interaction
        .create_response(ctx, Response::UpdateMessage(cancelled))
        .await
}

fn load_hunger_games_board(
    conn: &Connection,
    guild: u64,
    caller: u64,
    limit: usize,
) -> rusqlite::Result<(String, String)> {
    let mut stmt = conn.prepare(
        "SELECT t.user_id, COUNT(*), SUM(t.place = 1), SUM(t.kills), SUM(t.octagons)
         FROM games_hunger_tributes t JOIN games_hunger_games g ON g.id = t.game_id
         WHERE g.guild_id = ?1
         GROUP BY t.user_id
         ORDER BY 3 DESC, 4 DESC, 5 DESC, 2 ASC",
    )?;
    let all: Vec<(u64, u64, u64, u64, u64)> = stmt
        .query_map([guild], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let total_players = all.len();
    let rank = all.iter().position(|r| r.0 == caller).map(|i| i + 1);
    let games: u64 = conn.query_row(
        "SELECT COUNT(*) FROM games_hunger_games WHERE guild_id = ?1",
        [guild],
        |row| row.get(0),
    )?;
    let best: Option<(u64, u64)> = conn
        .query_row(
            "SELECT t.user_id, t.kills
             FROM games_hunger_tributes t JOIN games_hunger_games g ON g.id = t.game_id
             WHERE g.guild_id = ?1 AND t.kills > 0
             ORDER BY t.kills DESC, g.at ASC
             LIMIT 1",
            [guild],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let body = if all.is_empty() {
        "## 🏹 Hunger Games Leaderboard\nNo Hunger Games finished here yet. Start one with `/games hungergames`."
            .to_string()
    } else {
        let mut text = String::from("## 🏹 Hunger Games Leaderboard\n");
        for (i, &(user, played, wins, kills, octagons)) in all.iter().take(limit).enumerate() {
            let oct = match octagons {
                0 => String::new(),
                n => format!(" · 🏟️ {n}"),
            };
            text.push_str(&format!(
                "{} <@{user}> — **{wins}W** · 🗡️ {kills}{oct} ({})\n",
                rank_badge(i),
                count(played as usize, "game"),
            ));
        }
        text.trim_end().to_string()
    };

    let mut parts = vec![format!("{} played", count(games as usize, "game"))];
    if let Some((user, kills)) = best {
        parts.push(format!("Most kills in 1 game: <@{user}> ({kills})"));
    }
    match rank {
        Some(r) => parts.push(format!("Your rank: #{r} of {total_players}")),
        None if total_players > 0 => parts.push("You haven't played yet".to_string()),
        None => {}
    }
    Ok((body, parts.join(" · ")))
}

fn load_hunger_games_member(conn: &Connection, guild: u64, user: u64) -> rusqlite::Result<String> {
    let rec: Option<(u64, u64, u64, u64, u64)> = conn.query_row(
        "SELECT COUNT(*), SUM(t.place = 1), SUM(t.kills), MAX(t.kills), SUM(t.octagons)
             FROM games_hunger_tributes t JOIN games_hunger_games g ON g.id = t.game_id
             WHERE g.guild_id = ?1 AND t.user_id = ?2",
        params![guild, user],
        |row| {
            let games: u64 = row.get(0)?;
            if games == 0 {
                return Ok(None);
            }
            Ok(Some((
                games,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            )))
        },
    )?;
    Ok(match rec {
        Some((games, wins, kills, most_kills, octagons)) => format!(
            "🏹 **Hunger Games:** **{}** in {} · 🗡️ {} (best {most_kills}) · 🏟️ {}",
            count(wins as usize, "win"),
            count(games as usize, "game"),
            count(kills as usize, "kill"),
            count(octagons as usize, "Octagon"),
        ),
        None => "🏹 **Hunger Games:** No finished games yet.".to_string(),
    })
}

fn load_all_member_stats(conn: &Connection, guild: u64, user: u64) -> rusqlite::Result<String> {
    let hg = load_hunger_games_member(conn, guild, user)?;
    let c4 = match connect4::stats::record_of(conn, guild, user)? {
        Some(r) => {
            let pct = if r.games > 0 {
                (r.wins as f64 / r.games as f64 * 100.0).round() as u64
            } else {
                0
            };
            format!(
                "🔴 **Connect 4:** **{}W-{}L-{}D** ({pct}% across {} · PvP {}W · AI {}W)",
                r.wins,
                r.losses,
                r.draws,
                count(r.games as usize, "game"),
                r.pvp_wins,
                r.ai_wins,
            )
        }
        None => "🔴 **Connect 4:** No finished games yet.".to_string(),
    };
    let jg = match jenga::stats::record_of(conn, guild, user)? {
        Some(r) => format!(
            "🧱 **Jenga:** **{}W-{}L** duels · {} · best {} · 💥 {} collapses",
            r.duel_wins,
            r.duel_losses,
            count(r.pulls as usize, "pull"),
            r.best_pulls,
            r.collapses,
        ),
        None => "🧱 **Jenga:** No finished towers yet.".to_string(),
    };
    let wsi = match who_said_it::stats::record_of(conn, guild, user)? {
        Some(r) => format!(
            "🗨️ **Who Said It?:** **{}** in {} · ⭐ {} pts (best {} · ✅ {})",
            count(r.wins as usize, "win"),
            count(r.games as usize, "game"),
            r.total_score,
            r.best_score,
            r.correct,
        ),
        None => "🗨️ **Who Said It?:** No finished games yet.".to_string(),
    };
    Ok(format!(
        "## 👤 Game Stats for <@{user}>\n{hg}\n{c4}\n{jg}\n{wsi}"
    ))
}

fn run_leaderboard_tool_query(
    conn: &Connection,
    guild: u64,
    caller: u64,
    game: &str,
    target_user: Option<u64>,
    limit: usize,
) -> rusqlite::Result<String> {
    if let Some(uid) = target_user {
        return match game {
            "hungergames" | "hunger_games" => load_hunger_games_member(conn, guild, uid),
            "connect4" | "c4" => connect4::stats::load_member(conn, guild, uid),
            "jenga" => jenga::stats::load_member(conn, guild, uid),
            "whosaidit" | "who_said_it" | "wsi" => {
                who_said_it::stats::load_member(conn, guild, uid)
            }
            _ => load_all_member_stats(conn, guild, uid),
        };
    }
    match game {
        "hungergames" | "hunger_games" => {
            let (body, foot) = load_hunger_games_board(conn, guild, caller, limit)?;
            Ok(format!("{body}\n{foot}"))
        }
        "connect4" | "c4" => {
            let (body, foot) = connect4::stats::load_board(conn, guild, caller, limit)?;
            Ok(format!("{body}\n{foot}"))
        }
        "jenga" => {
            let (body, foot) = jenga::stats::load_board(conn, guild, caller, limit)?;
            Ok(format!("{body}\n{foot}"))
        }
        "whosaidit" | "who_said_it" | "wsi" => {
            let (body, foot) = who_said_it::stats::load_board(conn, guild, caller, limit)?;
            Ok(format!("{body}\n{foot}"))
        }
        _ => {
            let (hg_b, hg_f) = load_hunger_games_board(conn, guild, caller, limit.min(5))?;
            let (c4_b, c4_f) = connect4::stats::load_board(conn, guild, caller, limit.min(5))?;
            let (jg_b, jg_f) = jenga::stats::load_board(conn, guild, caller, limit.min(5))?;
            let (wsi_b, wsi_f) = who_said_it::stats::load_board(conn, guild, caller, limit.min(5))?;
            Ok(format!(
                "{hg_b}\n{hg_f}\n\n{c4_b}\n{c4_f}\n\n{jg_b}\n{jg_f}\n\n{wsi_b}\n{wsi_f}"
            ))
        }
    }
}

/// Which game's leaderboard to view or reset.
#[derive(CommandOption, CreateOption, Clone, Copy, Debug)]
pub enum LeaderboardGame {
    #[option(name = "Hunger Games", value = "hungergames")]
    HungerGames,
    #[option(name = "Connect 4", value = "connect4")]
    Connect4,
    #[option(name = "Jenga", value = "jenga")]
    Jenga,
    #[option(name = "Who Said It?", value = "whosaidit")]
    WhoSaidIt,
}

/// `/games leaderboard`
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "leaderboard",
    desc = "Show a game's leaderboard or one member's record in this server"
)]
pub struct Leaderboard {
    /// Which game's leaderboard to show (default: Hunger Games)
    pub game: Option<LeaderboardGame>,
    /// Show one member's record instead
    pub member: Option<Id<UserMarker>>,
}

/// `/games`: each game is a subcommand.
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "games",
    desc = "Games to play in the channel",
    contexts = "guild"
)]
pub enum GamesCommand {
    #[command(name = "whosaidit")]
    WhoSaidIt(who_said_it::WhoSaidIt),
    #[command(name = "hungergames")]
    HungerGames(hunger_games::HungerGames),
    #[command(name = "leaderboard")]
    Leaderboard(Leaderboard),
    #[command(name = "jenga")]
    Jenga(jenga::Jenga),
    #[command(name = "connect4")]
    Connect4(connect4::Connect4),
}

pub fn games() -> Command {
    Command::slash::<GamesCommand>(|ctx| Box::pin(run(ctx)))
}

async fn run(ctx: CommandCtx) -> Result<()> {
    match ctx.parse::<GamesCommand>()? {
        GamesCommand::WhoSaidIt(args) => who_said_it::who_said_it(&ctx, args).await,
        GamesCommand::HungerGames(_) => hunger_games::hunger_games(&ctx).await,
        GamesCommand::Leaderboard(args) => match (args.game, args.member) {
            (None, Some(member)) => {
                let guild = ctx
                    .guild_id()
                    .ok_or_else(|| user_error("Game leaderboards are only tracked in servers."))?
                    .get();
                let uid = member.get();
                let body = ctx
                    .bot
                    .db
                    .read(move |conn| Ok(load_all_member_stats(conn, guild, uid)?))
                    .await?;
                ctx.send(leaderboard_v2_card(
                    LeaderboardTab::MyStats,
                    body,
                    None,
                    ctx.bot.can_admin(ctx.author_id()),
                ))
                .await?;
                Ok(())
            }
            (Some(LeaderboardGame::HungerGames) | None, member) => {
                hunger_games::leaderboard(&ctx, member).await
            }
            (Some(LeaderboardGame::Connect4), member) => connect4::leaderboard(&ctx, member).await,
            (Some(LeaderboardGame::Jenga), member) => jenga::leaderboard(&ctx, member).await,
            (Some(LeaderboardGame::WhoSaidIt), member) => {
                who_said_it::leaderboard(&ctx, member).await
            }
        },
        GamesCommand::Jenga(args) => jenga::jenga(&ctx, args).await,
        GamesCommand::Connect4(args) => connect4::connect4(&ctx, args).await,
    }
}

/// Vivy's teal, down the side of every game embed.
const COLOR: u32 = 0x2bc4b4;

/// A name with Discord's formatting characters escaped, so `_moss_` doesn't turn italic.
fn escape(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if matches!(
            c,
            '*' | '_' | '~' | '`' | '|' | '>' | '#' | '[' | ']' | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Config;

    #[test]
    fn the_example_config_sets_every_game() {
        let config = Config::parse(include_str!("../../../config.example.toml")).unwrap();
        let settings: Settings = config.feature("games").unwrap();
        assert_eq!(settings.who_said_it.rounds, 10);
        assert_eq!(settings.who_said_it.lookback_days, 365);
        assert_eq!(settings.hunger_games.max_tributes, 24);
        assert_eq!(settings.hunger_games.auto_advance_seconds, 45);
        assert_eq!(settings.hunger_games.lobby_minutes, 10);
    }

    #[test]
    fn names_keep_their_underscores() {
        assert_eq!(escape("_moss_"), "\\_moss\\_");
        assert_eq!(escape("Cherry"), "Cherry");
    }

    #[test]
    fn leaderboard_v2_card_and_chat_tool_work() {
        use crate::core::db::test_connection;
        use twilight_model::channel::message::MessageFlags;

        let tools = Games.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, LEADERBOARD_TOOL);
        assert_eq!(
            Games.tool_status(LEADERBOARD_TOOL, &json!({})),
            Some("🏆 Checking game leaderboard…")
        );

        let card = leaderboard_v2_card(
            LeaderboardTab::Connect4,
            "## 🔴 Connect 4 Leaderboard\n🥇 <@1> — **3W-1L** (75%)".into(),
            Some("4 games played · Your rank: #1 of 2".into()),
            true,
        );
        assert!(
            card.flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        let j = serde_json::to_value(card.components.unwrap()).unwrap();
        let tabs = j[0]["components"][3]["components"].as_array().unwrap();
        assert_eq!(tabs.len(), 5);
        assert_eq!(tabs[0]["label"], "Hunger Games");
        assert_eq!(tabs[1]["label"], "Connect 4");
        assert_eq!(tabs[1]["disabled"], true);
        assert_eq!(tabs[2]["label"], "Jenga");
        assert_eq!(tabs[3]["label"], "Who Said It?");
        assert_eq!(tabs[4]["label"], "My Stats");
        assert!(!tabs[4]["disabled"].as_bool().unwrap_or(false));
        let reset_row = j[0]["components"][4]["components"].as_array().unwrap();
        assert_eq!(reset_row.len(), 1);
        assert_eq!(reset_row[0]["label"], "Reset Connect 4");
        assert_eq!(reset_row[0]["custom_id"], "games:lbreset:c4");

        // Non-admin card omits the red Reset row so non-admins aren't baited.
        let non_admin = leaderboard_v2_card(
            LeaderboardTab::Connect4,
            "## 🔴 Connect 4 Leaderboard".into(),
            None,
            false,
        );
        let na_json = serde_json::to_value(non_admin.components.unwrap()).unwrap();
        assert_eq!(na_json[0]["components"].as_array().unwrap().len(), 3);

        // My Stats tab omits the per-game Reset row even for admins.
        let me_card = leaderboard_v2_card(LeaderboardTab::MyStats, "My stats".into(), None, true);
        let me_json = serde_json::to_value(me_card.components.unwrap()).unwrap();
        let me_tabs = me_json[0]["components"][2]["components"]
            .as_array()
            .unwrap();
        assert_eq!(me_tabs.len(), 5);
        assert_eq!(me_json[0]["components"].as_array().unwrap().len(), 3);

        // `/games` no longer exposes `resetleaderboard`.
        let cmd = games().definition;
        let sub_names: Vec<&str> = cmd.options.iter().map(|o| o.name.as_ref()).collect();
        assert_eq!(
            sub_names,
            [
                "whosaidit",
                "hungergames",
                "leaderboard",
                "jenga",
                "connect4"
            ]
        );

        let conn = test_connection("games", MIGRATIONS);
        let all = run_leaderboard_tool_query(&conn, 42, 1, "all", None, 5).unwrap();
        assert!(all.contains("Hunger Games Leaderboard"), "{all}");
        assert!(all.contains("Connect 4 Leaderboard"), "{all}");
        assert!(all.contains("Jenga Leaderboard"), "{all}");
        assert!(all.contains("Who Said It? Leaderboard"), "{all}");
        let me = run_leaderboard_tool_query(&conn, 42, 1, "all", Some(1), 5).unwrap();
        assert!(me.contains("Game Stats for <@1>"), "{me}");
        assert!(me.contains("Who Said It?"), "{me}");
    }
}
