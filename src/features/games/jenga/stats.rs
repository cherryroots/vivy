//! 3D Physics Jenga stats: completed towers (collapses and mid-game resignations) are saved
//! per server, and `/games leaderboard game:jenga` shows the server's rankings or one
//! member's record.

use anyhow::Context as _;
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use super::ui::{GameState, GameStatus};
use crate::core::{CommandCtx, Result, user_error};
use crate::features::games::{LeaderboardTab, leaderboard_v2_card, rank_badge};
use crate::util::count;

/// Migration 6 of the `games` owner: stores finished Jenga towers per server.
pub const MIGRATION: &str = "CREATE TABLE games_jenga_matches (
    id INTEGER PRIMARY KEY,
    guild_id INTEGER NOT NULL,
    channel_id INTEGER NOT NULL,
    player1_id INTEGER NOT NULL,
    player2_id INTEGER,
    winner_id INTEGER,
    loser_id INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    is_duel INTEGER NOT NULL,
    total_pulls INTEGER NOT NULL,
    player1_pulls INTEGER NOT NULL,
    player2_pulls INTEGER NOT NULL DEFAULT 0,
    fell_count INTEGER NOT NULL DEFAULT 0,
    at INTEGER NOT NULL
);
CREATE INDEX games_jenga_matches_guild ON games_jenga_matches (guild_id);";

/// How many players the leaderboard shows.
const TOP: usize = 10;

/// Minimum successful pulls required before a resignation counts on the leaderboard,
/// so instant 0-pull resignations cannot farm duel wins or inflate games played.
const MIN_RESIGN_PULLS: u32 = 1;

/// Saves a finished Jenga match for a server. Does nothing if the game is still active
/// or was resigned before any block was pulled.
pub fn record(
    conn: &Connection,
    guild: u64,
    channel: u64,
    state: &GameState,
) -> rusqlite::Result<bool> {
    let Some(&player1_id) = state.players.first() else {
        return Ok(false);
    };
    let player2_id = state.players.get(1).copied();
    let is_duel = player2_id.is_some();

    let (outcome, loser_id, winner_id, fell_count) = match state.status {
        GameStatus::Collapsed {
            loser,
            winner,
            fell_count,
            ..
        } => ("collapsed", loser, winner, fell_count as i64),
        GameStatus::Resigned { loser, winner } => {
            if state.pulls_completed < MIN_RESIGN_PULLS {
                return Ok(false);
            }
            ("resigned", loser, winner, 0)
        }
        GameStatus::Playing | GameStatus::ShowingPull { .. } => return Ok(false),
    };

    conn.execute(
        "INSERT INTO games_jenga_matches
             (guild_id, channel_id, player1_id, player2_id, winner_id, loser_id,
              outcome, is_duel, total_pulls, player1_pulls, player2_pulls, fell_count, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            guild,
            channel,
            player1_id,
            player2_id,
            winner_id,
            loser_id,
            outcome,
            is_duel,
            state.pulls_completed as i64,
            state.pulls_by_player[0] as i64,
            state.pulls_by_player[1] as i64,
            fell_count,
            Utc::now().timestamp(),
        ],
    )?;
    Ok(true)
}

#[derive(Debug, PartialEq)]
pub(crate) struct Ranked {
    pub user: u64,
    pub games: u64,
    pub duel_wins: u64,
    pub pulls: u64,
    pub best_pulls: u64,
    pub collapses: u64,
}

pub(crate) fn top(conn: &Connection, guild: u64, limit: usize) -> rusqlite::Result<Vec<Ranked>> {
    let mut stmt = conn.prepare(
        "WITH participations AS (
             SELECT player1_id AS user_id,
                    player1_pulls AS user_pulls,
                    winner_id,
                    loser_id,
                    outcome
             FROM games_jenga_matches
             WHERE guild_id = ?1
             UNION ALL
             SELECT player2_id AS user_id,
                    player2_pulls AS user_pulls,
                    winner_id,
                    loser_id,
                    outcome
             FROM games_jenga_matches
             WHERE guild_id = ?1 AND player2_id IS NOT NULL
         )
         SELECT user_id,
                COUNT(*) AS games,
                SUM(CASE WHEN winner_id = user_id THEN 1 ELSE 0 END) AS duel_wins,
                SUM(user_pulls) AS pulls,
                MAX(user_pulls) AS best_pulls,
                SUM(CASE WHEN loser_id = user_id AND outcome = 'collapsed' THEN 1 ELSE 0 END) AS collapses
         FROM participations
         GROUP BY user_id
         ORDER BY duel_wins DESC, pulls DESC, best_pulls DESC, collapses ASC, games ASC
         LIMIT ?2",
    )?;
    stmt.query_map(params![guild, limit as i64], |row| {
        Ok(Ranked {
            user: row.get(0)?,
            games: row.get(1)?,
            duel_wins: row.get(2)?,
            pulls: row.get(3)?,
            best_pulls: row.get(4)?,
            collapses: row.get(5)?,
        })
    })?
    .collect()
}

pub(crate) fn games_played(conn: &Connection, guild: u64) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT COUNT(*) FROM games_jenga_matches WHERE guild_id = ?1",
        [guild],
        |row| row.get(0),
    )
}

/// Returns `(caller_rank_1_based, total_players)` for `caller` in this guild's Jenga rankings.
pub(crate) fn caller_rank(
    conn: &Connection,
    guild: u64,
    caller: u64,
) -> rusqlite::Result<(Option<usize>, usize)> {
    let all = top(conn, guild, 1000)?;
    let total = all.len();
    let rank = all.iter().position(|r| r.user == caller).map(|idx| idx + 1);
    Ok((rank, total))
}

/// The longest-standing tower in the server: `(total_pulls, player1_id, player2_id)`.
pub(crate) fn longest_tower(
    conn: &Connection,
    guild: u64,
) -> rusqlite::Result<Option<(u64, u64, Option<u64>)>> {
    conn.query_row(
        "SELECT total_pulls, player1_id, player2_id
         FROM games_jenga_matches
         WHERE guild_id = ?1 AND total_pulls > 0
         ORDER BY total_pulls DESC, at ASC
         LIMIT 1",
        [guild],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub games: u64,
    pub duel_wins: u64,
    pub duel_losses: u64,
    pub solo_games: u64,
    pub pulls: u64,
    pub best_pulls: u64,
    pub collapses: u64,
    pub biggest_crash: u64,
}

pub(crate) fn record_of(
    conn: &Connection,
    guild: u64,
    user: u64,
) -> rusqlite::Result<Option<Record>> {
    conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN winner_id = ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_duel = 1 AND loser_id = ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_duel = 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN player1_id = ?2 THEN player1_pulls ELSE player2_pulls END), 0),
                COALESCE(MAX(CASE WHEN player1_id = ?2 THEN player1_pulls ELSE player2_pulls END), 0),
                COALESCE(SUM(CASE WHEN loser_id = ?2 AND outcome = 'collapsed' THEN 1 ELSE 0 END), 0),
                COALESCE(MAX(CASE WHEN loser_id = ?2 AND outcome = 'collapsed' THEN fell_count ELSE 0 END), 0)
         FROM games_jenga_matches
         WHERE guild_id = ?1 AND (player1_id = ?2 OR player2_id = ?2)",
        params![guild, user],
        |row| {
            let games: u64 = row.get(0)?;
            if games == 0 {
                return Ok(None);
            }
            Ok(Some(Record {
                games,
                duel_wins: row.get(1)?,
                duel_losses: row.get(2)?,
                solo_games: row.get(3)?,
                pulls: row.get(4)?,
                best_pulls: row.get(5)?,
                collapses: row.get(6)?,
                biggest_crash: row.get(7)?,
            }))
        },
    )
    .optional()
    .map(|opt| opt.flatten())
}

fn reset(conn: &Connection, guild: u64) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM games_jenga_matches WHERE guild_id = ?1",
        [guild],
    )
}

/// `/games leaderboard game:jenga [member]`
pub async fn leaderboard(ctx: &CommandCtx, member: Option<Id<UserMarker>>) -> Result<()> {
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?
        .get();
    let caller = ctx.author_id().get();
    let card = match member {
        Some(member) => {
            let user = member.get();
            let record = ctx
                .bot
                .db
                .call(move |conn| Ok(record_of(conn, guild, user)?))
                .await?;
            leaderboard_v2_card(
                LeaderboardTab::MyStats,
                member_text(user, record.as_ref()),
                None,
            )
        }
        None => {
            let (ranked, games, best, (rank, total)) = ctx
                .bot
                .db
                .call(move |conn| {
                    Ok((
                        top(conn, guild, TOP)?,
                        games_played(conn, guild)?,
                        longest_tower(conn, guild)?,
                        caller_rank(conn, guild, caller)?,
                    ))
                })
                .await?;
            let footer = format_footer(games, best, rank, total);
            leaderboard_v2_card(LeaderboardTab::Jenga, board(&ranked), Some(footer))
        }
    };
    ctx.send(card).await?;
    Ok(())
}

/// Formatted server board + caller rank footer for the unified V2 leaderboard & chat tool.
pub(crate) fn load_board(
    conn: &Connection,
    guild: u64,
    caller: u64,
    limit: usize,
) -> rusqlite::Result<(String, String)> {
    let ranked = top(conn, guild, limit)?;
    let games = games_played(conn, guild)?;
    let best = longest_tower(conn, guild)?;
    let (rank, total) = caller_rank(conn, guild, caller)?;
    Ok((board(&ranked), format_footer(games, best, rank, total)))
}

pub(crate) fn load_member(conn: &Connection, guild: u64, user: u64) -> rusqlite::Result<String> {
    let rec = record_of(conn, guild, user)?;
    Ok(member_text(user, rec.as_ref()))
}

fn format_footer(
    games: u64,
    best: Option<(u64, u64, Option<u64>)>,
    rank: Option<usize>,
    total: usize,
) -> String {
    let mut parts = vec![format!("{} played", count(games as usize, "tower"))];
    if let Some((pulls, p1, p2)) = best {
        let who = match p2 {
            Some(p2) => format!("<@{p1}> vs <@{p2}>"),
            None => format!("<@{p1}>"),
        };
        parts.push(format!(
            "Longest: {} ({who})",
            count(pulls as usize, "pull")
        ));
    }
    match rank {
        Some(r) => parts.push(format!("Your rank: #{r} of {total}")),
        None if total > 0 => parts.push("You haven't played yet".to_string()),
        None => {}
    }
    parts.join(" · ")
}

/// `/games resetleaderboard game:jenga` (admin-only, ephemeral).
pub async fn reset_leaderboard(ctx: &CommandCtx) -> Result<()> {
    if !ctx.bot.is_admin(ctx.author_id()) {
        return Err(user_error("Only admins can use this command."));
    }
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?
        .get();
    let cleared = ctx.bot.db.call(move |conn| Ok(reset(conn, guild)?)).await?;
    tracing::info!(guild, cleared, "Jenga leaderboard reset");
    ctx.say(format!(
        "Reset: deleted {} from the Jenga leaderboard. Everyone's wins and pulls start from zero.",
        count(cleared, "saved tower")
    ))
    .await?;
    Ok(())
}

pub(crate) fn board(ranked: &[Ranked]) -> String {
    if ranked.is_empty() {
        return "## 🧱 Jenga Leaderboard\nNo Jenga towers finished here yet. Start one with `/games jenga`."
            .to_string();
    }
    let mut text = String::from("## 🧱 Jenga Leaderboard\n");
    for (i, r) in ranked.iter().enumerate() {
        let wins = match r.duel_wins {
            0 => String::new(),
            n => format!("**{n}W** · "),
        };
        text.push_str(&format!(
            "{} <@{}> — {wins}{} · best {} · 💥 {}\n",
            rank_badge(i),
            r.user,
            count(r.pulls as usize, "pull"),
            r.best_pulls,
            r.collapses,
        ));
    }
    text.trim_end().to_string()
}

fn member_text(user: u64, record: Option<&Record>) -> String {
    let Some(r) = record else {
        return format!("🧱 <@{user}> hasn't finished a Jenga tower here yet.");
    };
    let duel_losses = if r.duel_losses == 1 {
        "1 loss".to_string()
    } else {
        format!("{} losses", r.duel_losses)
    };
    let crash_note = match r.biggest_crash {
        0 => String::new(),
        n => format!(" (biggest crash: {})", count(n as usize, "block")),
    };
    format!(
        "## 🧱 <@{user}> in Jenga\n\
         🏆 Duels: {} · ❌ {duel_losses} · 🗼 Solo: {}\n\
         🪵 {} completed (best single tower: {})\n\
         💥 {}{crash_note}",
        count(r.duel_wins as usize, "win"),
        count(r.solo_games as usize, "tower"),
        count(r.pulls as usize, "pull"),
        count(r.best_pulls as usize, "pull"),
        count(r.collapses as usize, "collapse"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::games::jenga::ui::Slot;

    fn open_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATION).unwrap();
        conn
    }

    #[test]
    fn records_ranks_and_resets_jenga_towers() {
        let conn = open_db();

        // 1v1 duel: player 10 gets 2 pulls, player 20 gets 1 pull then collapses on 4th pull.
        let mut duel = GameState::new(1, 10, Some(20));
        duel.apply_pull_result(10, 5, Slot::Center, vec![], false, 0);
        duel.begin_next_turn();
        duel.apply_pull_result(20, 4, Slot::Left, vec![], false, 0);
        duel.begin_next_turn();
        duel.apply_pull_result(10, 3, Slot::Center, vec![], false, 0);
        duel.begin_next_turn();
        duel.apply_pull_result(20, 2, Slot::Right, vec![], true, 14);
        assert!(record(&conn, 1, 100, &duel).unwrap());

        // Instant 0-pull resignation is ignored.
        let mut early = GameState::new(2, 10, Some(20));
        early.resign(10);
        assert!(!record(&conn, 1, 100, &early).unwrap());

        // Solo tower: player 20 gets 5 pulls then collapses.
        let mut solo = GameState::new(3, 20, None);
        for _ in 0..5 {
            solo.apply_pull_result(20, 5, Slot::Center, vec![], false, 0);
            solo.begin_next_turn();
        }
        solo.apply_pull_result(20, 1, Slot::Left, vec![], true, 22);
        assert!(record(&conn, 1, 100, &solo).unwrap());

        assert_eq!(games_played(&conn, 1).unwrap(), 2);
        let ranked = top(&conn, 1, TOP).unwrap();
        assert_eq!(ranked.len(), 2);
        // Player 10 has 1 duel win -> ranks first ahead of player 20 (0 duel wins, 6 pulls).
        assert_eq!(ranked[0].user, 10);
        assert_eq!(ranked[0].duel_wins, 1);
        assert_eq!(ranked[0].pulls, 2);
        assert_eq!(ranked[0].collapses, 0);

        assert_eq!(ranked[1].user, 20);
        assert_eq!(ranked[1].duel_wins, 0);
        assert_eq!(ranked[1].pulls, 6);
        assert_eq!(ranked[1].best_pulls, 5);
        assert_eq!(ranked[1].collapses, 2);

        let rec = record_of(&conn, 1, 20).unwrap().unwrap();
        assert_eq!(rec.games, 2);
        assert_eq!(rec.duel_losses, 1);
        assert_eq!(rec.solo_games, 1);
        assert_eq!(rec.biggest_crash, 22);

        let best = longest_tower(&conn, 1).unwrap().unwrap();
        assert_eq!(best, (5, 20, None));

        let cleared = reset(&conn, 1).unwrap();
        assert_eq!(cleared, 2);
        assert_eq!(games_played(&conn, 1).unwrap(), 0);
    }
}
