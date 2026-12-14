//! Connect 4 match stats: every completed match in a server is saved, and
//! `/games leaderboard game:connect4` shows the server's rankings or one member's record.

use anyhow::Context as _;
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use super::game::{GameState, GameStatus, Piece};
use crate::core::{CommandCtx, Result, user_error};
use crate::features::games::{LeaderboardTab, leaderboard_v2_card, rank_badge};
use crate::util::count;

/// Migration 5 of the `games` owner: stores finished Connect 4 matches per server.
pub const MIGRATION: &str = "CREATE TABLE games_connect4_matches (
    id INTEGER PRIMARY KEY,
    guild_id INTEGER NOT NULL,
    channel_id INTEGER NOT NULL,
    red_user_id INTEGER,
    yellow_user_id INTEGER,
    winner_user_id INTEGER,
    outcome TEXT NOT NULL,
    vs_ai INTEGER NOT NULL,
    difficulty TEXT,
    moves INTEGER NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX games_connect4_matches_guild ON games_connect4_matches (guild_id);";

/// How many players the leaderboard shows.
const TOP: usize = 10;

/// Minimum moves required before a resignation counts on the leaderboard,
/// so instant 0-move resignations cannot farm wins.
const MIN_RESIGN_MOVES: usize = 2;

/// Saves a finished Connect 4 match for a server. Does nothing if the game is still
/// playing or was resigned before both sides made a move.
pub fn record(
    conn: &Connection,
    guild: u64,
    channel: u64,
    state: &GameState,
) -> rusqlite::Result<bool> {
    let moves = state.board.move_count();
    let (outcome, winner_piece) = match state.status {
        GameStatus::Playing => return Ok(false),
        GameStatus::Won { winner, .. } => (piece_str(winner), Some(winner)),
        GameStatus::Draw => ("draw", None),
        GameStatus::Resigned { loser } => {
            if moves < MIN_RESIGN_MOVES {
                return Ok(false);
            }
            let winner = loser.other();
            (piece_str(winner), Some(winner))
        }
    };

    let winner_user_id = winner_piece.and_then(|p| state.player_of(p));
    let vs_ai = state.is_vs_ai();
    let difficulty = vs_ai.then(|| state.difficulty.label().to_ascii_lowercase());

    conn.execute(
        "INSERT INTO games_connect4_matches
             (guild_id, channel_id, red_user_id, yellow_user_id, winner_user_id,
              outcome, vs_ai, difficulty, moves, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            guild,
            channel,
            state.red_player,
            state.yellow_player,
            winner_user_id,
            outcome,
            vs_ai,
            difficulty,
            moves as i64,
            Utc::now().timestamp(),
        ],
    )?;
    Ok(true)
}

fn piece_str(piece: Piece) -> &'static str {
    match piece {
        Piece::Red => "red",
        Piece::Yellow => "yellow",
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Ranked {
    pub user: u64,
    pub games: u64,
    pub wins: u64,
    pub draws: u64,
    pub losses: u64,
}

pub(crate) fn top(conn: &Connection, guild: u64, limit: usize) -> rusqlite::Result<Vec<Ranked>> {
    let mut stmt = conn.prepare(
        "WITH participations AS (
             SELECT red_user_id AS user_id, winner_user_id, outcome
             FROM games_connect4_matches
             WHERE guild_id = ?1 AND red_user_id IS NOT NULL
             UNION ALL
             SELECT yellow_user_id AS user_id, winner_user_id, outcome
             FROM games_connect4_matches
             WHERE guild_id = ?1 AND yellow_user_id IS NOT NULL
         )
         SELECT user_id,
                COUNT(*) AS games,
                SUM(CASE WHEN winner_user_id = user_id THEN 1 ELSE 0 END) AS wins,
                SUM(CASE WHEN outcome = 'draw' THEN 1 ELSE 0 END) AS draws,
                SUM(CASE WHEN outcome != 'draw' AND (winner_user_id IS NULL OR winner_user_id != user_id) THEN 1 ELSE 0 END) AS losses
         FROM participations
         GROUP BY user_id
         ORDER BY wins DESC, draws DESC, losses ASC, games ASC
         LIMIT ?2",
    )?;
    stmt.query_map(params![guild, limit as i64], |row| {
        Ok(Ranked {
            user: row.get(0)?,
            games: row.get(1)?,
            wins: row.get(2)?,
            draws: row.get(3)?,
            losses: row.get(4)?,
        })
    })?
    .collect()
}

pub(crate) fn games_played(conn: &Connection, guild: u64) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT COUNT(*) FROM games_connect4_matches WHERE guild_id = ?1",
        [guild],
        |row| row.get(0),
    )
}

/// Returns `(caller_rank_1_based, total_players)` for `caller` in this guild's Connect 4 rankings.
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

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub games: u64,
    pub wins: u64,
    pub draws: u64,
    pub losses: u64,
    pub pvp_wins: u64,
    pub ai_wins: u64,
    pub hard_ai_wins: u64,
}

pub(crate) fn record_of(
    conn: &Connection,
    guild: u64,
    user: u64,
) -> rusqlite::Result<Option<Record>> {
    conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN winner_user_id = ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome = 'draw' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome != 'draw' AND (winner_user_id IS NULL OR winner_user_id != ?2) THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN vs_ai = 0 AND winner_user_id = ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN vs_ai = 1 AND winner_user_id = ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN vs_ai = 1 AND difficulty = 'hard' AND winner_user_id = ?2 THEN 1 ELSE 0 END), 0)
         FROM games_connect4_matches
         WHERE guild_id = ?1 AND (red_user_id = ?2 OR yellow_user_id = ?2)",
        params![guild, user],
        |row| {
            let games: u64 = row.get(0)?;
            if games == 0 {
                return Ok(None);
            }
            Ok(Some(Record {
                games,
                wins: row.get(1)?,
                draws: row.get(2)?,
                losses: row.get(3)?,
                pvp_wins: row.get(4)?,
                ai_wins: row.get(5)?,
                hard_ai_wins: row.get(6)?,
            }))
        },
    )
    .optional()
    .map(|opt| opt.flatten())
}

fn reset(conn: &Connection, guild: u64) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM games_connect4_matches WHERE guild_id = ?1",
        [guild],
    )
}

/// `/games leaderboard game:connect4 [member]`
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
            let (ranked, games, (rank, total)) = ctx
                .bot
                .db
                .call(move |conn| {
                    Ok((
                        top(conn, guild, TOP)?,
                        games_played(conn, guild)?,
                        caller_rank(conn, guild, caller)?,
                    ))
                })
                .await?;
            let footer = format_footer(games, rank, total);
            leaderboard_v2_card(LeaderboardTab::Connect4, board(&ranked), Some(footer))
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
    let (rank, total) = caller_rank(conn, guild, caller)?;
    Ok((board(&ranked), format_footer(games, rank, total)))
}

pub(crate) fn load_member(conn: &Connection, guild: u64, user: u64) -> rusqlite::Result<String> {
    let rec = record_of(conn, guild, user)?;
    Ok(member_text(user, rec.as_ref()))
}

fn format_footer(games: u64, rank: Option<usize>, total: usize) -> String {
    let base = format!("{} played", count(games as usize, "game"));
    match rank {
        Some(r) => format!("{base} · Your rank: #{r} of {total}"),
        None if total > 0 => format!("{base} · You haven't played yet"),
        None => base,
    }
}

/// `/games resetleaderboard game:connect4` (admin-only, ephemeral).
pub async fn reset_leaderboard(ctx: &CommandCtx) -> Result<()> {
    if !ctx.bot.is_admin(ctx.author_id()) {
        return Err(user_error("Only admins can use this command."));
    }
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?
        .get();
    let cleared = ctx.bot.db.call(move |conn| Ok(reset(conn, guild)?)).await?;
    tracing::info!(guild, cleared, "Connect 4 leaderboard reset");
    ctx.say(format!(
        "Reset: deleted {} from the Connect 4 leaderboard. Everyone's record starts from zero.",
        count(cleared, "saved game")
    ))
    .await?;
    Ok(())
}

pub(crate) fn board(ranked: &[Ranked]) -> String {
    if ranked.is_empty() {
        return "## 🔴 Connect 4 Leaderboard\nNo Connect 4 matches finished here yet. Start one with `/games connect4`."
            .to_string();
    }
    let mut text = String::from("## 🔴 Connect 4 Leaderboard\n");
    for (i, r) in ranked.iter().enumerate() {
        let draws = match r.draws {
            0 => String::new(),
            n => format!("-{n}D"),
        };
        let win_pct = if r.games > 0 {
            (r.wins as f64 / r.games as f64 * 100.0).round() as u64
        } else {
            0
        };
        text.push_str(&format!(
            "{} <@{}> — **{}W-{}L{draws}** ({win_pct}%)\n",
            rank_badge(i),
            r.user,
            r.wins,
            r.losses,
        ));
    }
    text.trim_end().to_string()
}

fn member_text(user: u64, record: Option<&Record>) -> String {
    let Some(r) = record else {
        return format!("🔴🟡 <@{user}> hasn't finished a Connect 4 match here yet.");
    };
    let win_pct = if r.games > 0 {
        (r.wins as f64 / r.games as f64 * 100.0).round() as u64
    } else {
        0
    };
    let hard_note = match r.hard_ai_wins {
        0 => String::new(),
        n => format!(" ({n} on Hard)"),
    };
    let losses = if r.losses == 1 {
        "1 loss".to_string()
    } else {
        format!("{} losses", r.losses)
    };
    format!(
        "## 🔴🟡 <@{user}> in Connect 4\n\
         🏆 {} · ❌ {losses} · 🤝 {} ({win_pct}% win rate across {})\n\
         ⚔️ PvP wins: {} · 🤖 vs Vivy wins: {}{hard_note}",
        count(r.wins as usize, "win"),
        count(r.draws as usize, "draw"),
        count(r.games as usize, "game"),
        r.pvp_wins,
        r.ai_wins,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::games::connect4::game::Difficulty;

    fn open_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATION).unwrap();
        conn
    }

    fn finished_pvp_win(red: u64, yellow: u64) -> GameState {
        let mut g = GameState::new(
            1,
            Some(red),
            "Red".into(),
            Some(yellow),
            "Yellow".into(),
            Difficulty::Medium,
        );
        // Red wins vertically in col 0
        for _ in 0..3 {
            g.play_column(0);
            g.play_column(1);
        }
        g.play_column(0);
        assert!(matches!(
            g.status,
            GameStatus::Won {
                winner: Piece::Red,
                ..
            }
        ));
        g
    }

    #[test]
    fn records_ranks_and_resets_connect4_matches() {
        let conn = open_db();
        let g1 = finished_pvp_win(10, 20);
        assert!(record(&conn, 1, 100, &g1).unwrap());

        // Instant 0-move resignation is ignored
        let mut g_early = GameState::new(
            2,
            Some(10),
            "Red".into(),
            Some(20),
            "Yellow".into(),
            Difficulty::Medium,
        );
        g_early.resign(Piece::Red);
        assert!(!record(&conn, 1, 100, &g_early).unwrap());

        // vs-Vivy Hard win by user 20
        let mut g_ai = GameState::new(
            3,
            Some(20),
            "P2".into(),
            None,
            "Vivy".into(),
            Difficulty::Hard,
        );
        for _ in 0..3 {
            g_ai.play_column(0);
            g_ai.play_column(1);
        }
        g_ai.play_column(0);
        assert!(record(&conn, 1, 100, &g_ai).unwrap());

        assert_eq!(games_played(&conn, 1).unwrap(), 2);
        let ranked = top(&conn, 1, TOP).unwrap();
        assert_eq!(ranked.len(), 2);
        // User 10 has 1W 0L, User 20 has 1W 1L -> 10 ranks ahead on fewer losses
        assert_eq!(ranked[0].user, 10);
        assert_eq!(ranked[0].wins, 1);
        assert_eq!(ranked[0].losses, 0);
        assert_eq!(ranked[1].user, 20);
        assert_eq!(ranked[1].wins, 1);
        assert_eq!(ranked[1].losses, 1);

        let rec = record_of(&conn, 1, 20).unwrap().unwrap();
        assert_eq!(rec.games, 2);
        assert_eq!(rec.wins, 1);
        assert_eq!(rec.ai_wins, 1);
        assert_eq!(rec.hard_ai_wins, 1);
        assert_eq!(rec.pvp_wins, 0);

        let cleared = reset(&conn, 1).unwrap();
        assert_eq!(cleared, 2);
        assert_eq!(games_played(&conn, 1).unwrap(), 0);
        assert!(top(&conn, 1, TOP).unwrap().is_empty());
    }
}
