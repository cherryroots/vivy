//! Who Said It? stats: every completed game in a server is saved, and
//! `/games leaderboard game:whosaidit` shows the server's rankings or one member's record.

use anyhow::Context as _;
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use crate::core::{CommandCtx, Result};
use crate::features::games::{LeaderboardTab, leaderboard_v2_card, rank_badge};
use crate::util::count;

/// Migration 7 of the `games` owner: stores finished Who Said It? games and per-player scores.
pub const MIGRATION: &str = "CREATE TABLE games_who_said_it_matches (
    id INTEGER PRIMARY KEY,
    guild_id INTEGER NOT NULL,
    channel_id INTEGER NOT NULL,
    rounds INTEGER NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX games_who_said_it_matches_guild ON games_who_said_it_matches (guild_id);
CREATE TABLE games_who_said_it_players (
    match_id INTEGER NOT NULL REFERENCES games_who_said_it_matches(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL,
    score INTEGER NOT NULL,
    correct INTEGER NOT NULL,
    place INTEGER NOT NULL,
    PRIMARY KEY (match_id, user_id)
);
CREATE INDEX games_who_said_it_players_user ON games_who_said_it_players (user_id);";

/// How many players the leaderboard shows.
const TOP: usize = 10;

/// Saves a finished Who Said It? game for a server. `results` must be sorted best score first
/// as `(user_id, score, correct_answers)`. Does nothing if nobody played or 0 rounds ran.
pub fn record(
    conn: &mut Connection,
    guild: u64,
    channel: u64,
    rounds: usize,
    results: &[(u64, u32, u32)],
) -> rusqlite::Result<bool> {
    if results.is_empty() || rounds == 0 {
        return Ok(false);
    }
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO games_who_said_it_matches (guild_id, channel_id, rounds, at)
         VALUES (?1, ?2, ?3, ?4)",
        params![guild, channel, rounds as i64, Utc::now().timestamp()],
    )?;
    let match_id = tx.last_insert_rowid();

    let mut prev_score: Option<u32> = None;
    let mut prev_place: i64 = 1;
    for (idx, &(user_id, score, correct)) in results.iter().enumerate() {
        // Players with 0 points never earn a 1st-place win even if everyone scored 0.
        let place = if score == 0 {
            2.max(idx as i64 + 1)
        } else if prev_score == Some(score) {
            prev_place
        } else {
            idx as i64 + 1
        };
        prev_score = Some(score);
        prev_place = place;

        tx.execute(
            "INSERT OR REPLACE INTO games_who_said_it_players
                 (match_id, user_id, score, correct, place)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![match_id, user_id, score as i64, correct as i64, place],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

#[derive(Debug, PartialEq)]
pub(crate) struct Ranked {
    pub user: u64,
    pub games: u64,
    pub wins: u64,
    pub total_score: u64,
    pub best_score: u64,
    pub correct: u64,
}

pub(crate) fn top(conn: &Connection, guild: u64, limit: usize) -> rusqlite::Result<Vec<Ranked>> {
    let mut stmt = conn.prepare(
        "SELECT p.user_id,
                COUNT(*) AS games,
                SUM(CASE WHEN p.place = 1 THEN 1 ELSE 0 END) AS wins,
                SUM(p.score) AS total_score,
                MAX(p.score) AS best_score,
                SUM(p.correct) AS correct
         FROM games_who_said_it_players p
         JOIN games_who_said_it_matches m ON m.id = p.match_id
         WHERE m.guild_id = ?1
         GROUP BY p.user_id
         ORDER BY wins DESC, total_score DESC, best_score DESC, games ASC
         LIMIT ?2",
    )?;
    stmt.query_map(params![guild, limit as i64], |row| {
        Ok(Ranked {
            user: row.get(0)?,
            games: row.get(1)?,
            wins: row.get(2)?,
            total_score: row.get(3)?,
            best_score: row.get(4)?,
            correct: row.get(5)?,
        })
    })?
    .collect()
}

pub(crate) fn games_played(conn: &Connection, guild: u64) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT COUNT(*) FROM games_who_said_it_matches WHERE guild_id = ?1",
        [guild],
        |row| row.get(0),
    )
}

/// Returns `(caller_rank_1_based, total_players)` for `caller` in this guild's rankings.
pub(crate) fn caller_rank(
    conn: &Connection,
    guild: u64,
    caller: u64,
) -> rusqlite::Result<(Option<usize>, usize)> {
    let all = top(conn, guild, 1000)?;
    let total = all.len();
    let rank = all.iter().position(|r| r.user == caller).map(|i| i + 1);
    Ok((rank, total))
}

/// Highest single-game score in the server: `(user_id, score)`.
pub(crate) fn high_score(conn: &Connection, guild: u64) -> rusqlite::Result<Option<(u64, u64)>> {
    conn.query_row(
        "SELECT p.user_id, p.score
         FROM games_who_said_it_players p
         JOIN games_who_said_it_matches m ON m.id = p.match_id
         WHERE m.guild_id = ?1 AND p.score > 0
         ORDER BY p.score DESC, m.at ASC
         LIMIT 1",
        [guild],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub games: u64,
    pub wins: u64,
    pub total_score: u64,
    pub best_score: u64,
    pub correct: u64,
}

pub(crate) fn record_of(
    conn: &Connection,
    guild: u64,
    user: u64,
) -> rusqlite::Result<Option<Record>> {
    conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN p.place = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(p.score), 0),
                COALESCE(MAX(p.score), 0),
                COALESCE(SUM(p.correct), 0)
         FROM games_who_said_it_players p
         JOIN games_who_said_it_matches m ON m.id = p.match_id
         WHERE m.guild_id = ?1 AND p.user_id = ?2",
        params![guild, user],
        |row| {
            let games: u64 = row.get(0)?;
            if games == 0 {
                return Ok(None);
            }
            Ok(Some(Record {
                games,
                wins: row.get(1)?,
                total_score: row.get(2)?,
                best_score: row.get(3)?,
                correct: row.get(4)?,
            }))
        },
    )
    .optional()
    .map(|opt| opt.flatten())
}

pub(crate) fn reset(conn: &mut Connection, guild: u64) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM games_who_said_it_players WHERE match_id IN
             (SELECT id FROM games_who_said_it_matches WHERE guild_id = ?1)",
        [guild],
    )?;
    let matches = tx.execute(
        "DELETE FROM games_who_said_it_matches WHERE guild_id = ?1",
        [guild],
    )?;
    tx.commit()?;
    Ok(matches)
}

/// `/games leaderboard game:whosaidit [member]`
pub async fn leaderboard(ctx: &CommandCtx, member: Option<Id<UserMarker>>) -> Result<()> {
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?
        .get();
    let caller = ctx.author_id().get();
    let show_reset = ctx.bot.can_admin(ctx.author_id());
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
                show_reset,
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
                        high_score(conn, guild)?,
                        caller_rank(conn, guild, caller)?,
                    ))
                })
                .await?;
            let footer = format_footer(games, best, rank, total);
            leaderboard_v2_card(
                LeaderboardTab::WhoSaidIt,
                board(&ranked),
                Some(footer),
                show_reset,
            )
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
    let best = high_score(conn, guild)?;
    let (rank, total) = caller_rank(conn, guild, caller)?;
    Ok((board(&ranked), format_footer(games, best, rank, total)))
}

pub(crate) fn load_member(conn: &Connection, guild: u64, user: u64) -> rusqlite::Result<String> {
    let rec = record_of(conn, guild, user)?;
    Ok(member_text(user, rec.as_ref()))
}

fn format_footer(
    games: u64,
    best: Option<(u64, u64)>,
    rank: Option<usize>,
    total: usize,
) -> String {
    let mut parts = vec![format!("{} played", count(games as usize, "game"))];
    if let Some((user, score)) = best {
        parts.push(format!("High score: <@{user}> ({score} pts)"));
    }
    match rank {
        Some(r) => parts.push(format!("Your rank: #{r} of {total}")),
        None if total > 0 => parts.push("You haven't played yet".to_string()),
        None => {}
    }
    parts.join(" · ")
}

pub(crate) fn board(ranked: &[Ranked]) -> String {
    if ranked.is_empty() {
        return "## 🗨️ Who Said It? Leaderboard\nNo Who Said It? games finished here yet. Start one with `/games whosaidit`."
            .to_string();
    }
    let mut text = String::from("## 🗨️ Who Said It? Leaderboard\n");
    for (i, r) in ranked.iter().enumerate() {
        text.push_str(&format!(
            "{} <@{}> — **{}W** · {} pts (best {} · ✅ {}) · {}\n",
            rank_badge(i),
            r.user,
            r.wins,
            r.total_score,
            r.best_score,
            r.correct,
            count(r.games as usize, "game"),
        ));
    }
    text.trim_end().to_string()
}

fn member_text(user: u64, record: Option<&Record>) -> String {
    let Some(r) = record else {
        return format!("🗨️ <@{user}> hasn't finished a Who Said It? game here yet.");
    };
    format!(
        "## 🗨️ <@{user}> in Who Said It?\n\
         🏆 {} in {}\n\
         ⭐ {} total pts (best game: {} pts)\n\
         ✅ {} correct guesses",
        count(r.wins as usize, "win"),
        count(r.games as usize, "game"),
        r.total_score,
        r.best_score,
        r.correct,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATION).unwrap();
        conn
    }

    #[test]
    fn records_ranks_ties_and_resets_who_said_it_games() {
        let mut conn = open_db();

        // Empty or 0-round games are ignored.
        assert!(!record(&mut conn, 1, 100, 5, &[]).unwrap());
        assert!(!record(&mut conn, 1, 100, 0, &[(10, 200, 1)]).unwrap());

        // Game 1: player 10 wins (540 pts, 3 correct), player 20 second (320 pts, 2 correct).
        assert!(record(&mut conn, 1, 100, 5, &[(10, 540, 3), (20, 320, 2)]).unwrap());
        // Game 2: tie for 1st between 10 and 20 (both 400 pts) — both get a win!
        assert!(
            record(
                &mut conn,
                1,
                100,
                5,
                &[(10, 400, 2), (20, 400, 2), (30, 0, 0)]
            )
            .unwrap()
        );

        assert_eq!(games_played(&conn, 1).unwrap(), 2);
        let ranked = top(&conn, 1, TOP).unwrap();
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].user, 10);
        assert_eq!(ranked[0].wins, 2);
        assert_eq!(ranked[0].total_score, 940);
        assert_eq!(ranked[0].best_score, 540);
        assert_eq!(ranked[0].correct, 5);

        assert_eq!(ranked[1].user, 20);
        assert_eq!(ranked[1].wins, 1);
        assert_eq!(ranked[1].total_score, 720);

        // Player 30 scored 0 -> 0 wins.
        assert_eq!(ranked[2].user, 30);
        assert_eq!(ranked[2].wins, 0);

        let rec = record_of(&conn, 1, 10).unwrap().unwrap();
        assert_eq!(rec.games, 2);
        assert_eq!(rec.wins, 2);
        assert_eq!(high_score(&conn, 1).unwrap(), Some((10, 540)));

        let (board_txt, footer) = load_board(&conn, 1, 20, TOP).unwrap();
        assert!(board_txt.contains("Who Said It? Leaderboard"));
        assert!(footer.contains("Your rank: #2 of 3"));

        let cleared = reset(&mut conn, 1).unwrap();
        assert_eq!(cleared, 2);
        assert_eq!(games_played(&conn, 1).unwrap(), 0);
    }
}
