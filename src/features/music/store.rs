//! Tracks generated with Lyria 4, for monthly limits, status stats, Song Plan lookup,
//! and multi-turn edits / branching.

use rusqlite::{Connection, OptionalExtension as _, Row, params};

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE music_tracks (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        guild_id INTEGER,
        channel_id INTEGER NOT NULL,
        -- Who asked for it.
        user_id INTEGER NOT NULL,
        -- Lyria 4 interaction ID for chaining follow-up edits via previous_interaction_id.
        interaction_id TEXT NOT NULL,
        parent_interaction_id TEXT,
        model TEXT NOT NULL,
        title TEXT,
        prompt TEXT NOT NULL,
        lyrics TEXT,
        usd REAL NOT NULL,
        at INTEGER NOT NULL
    );
    CREATE INDEX music_tracks_at ON music_tracks (at);
    CREATE INDEX music_tracks_channel_at ON music_tracks (channel_id, at DESC);",
    // 2: store Discord attachment filename (for reply-to-track matching) and edit mode
    "ALTER TABLE music_tracks ADD COLUMN filename TEXT;
    ALTER TABLE music_tracks ADD COLUMN edit_mode TEXT;
    CREATE INDEX music_tracks_channel_filename ON music_tracks (channel_id, filename, at DESC);",
    // 3: indexes for scope dashboard queries, per-user monthly quota, and filename lookup
    "CREATE INDEX IF NOT EXISTS music_tracks_guild_at ON music_tracks (guild_id, at DESC, id DESC);
    CREATE INDEX IF NOT EXISTS music_tracks_user_at ON music_tracks (user_id, at DESC, id DESC);
    CREATE INDEX IF NOT EXISTS music_tracks_channel_lower_fn ON music_tracks (channel_id, lower(filename));",
];

/// One generated or edited song to insert.
pub struct TrackRecord {
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub user_id: u64,
    pub interaction_id: String,
    pub parent_interaction_id: Option<String>,
    pub model: String,
    pub title: Option<String>,
    pub filename: Option<String>,
    pub edit_mode: Option<String>,
    pub prompt: String,
    pub lyrics: Option<String>,
    pub usd: f64,
    pub at: i64,
}

/// Stored metadata + Song Plan for a previously generated Lyria 4 track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDetail {
    pub id: i64,
    pub user_id: u64,
    pub interaction_id: String,
    pub parent_interaction_id: Option<String>,
    pub model: String,
    pub title: Option<String>,
    pub filename: Option<String>,
    pub edit_mode: Option<String>,
    pub prompt: String,
    pub lyrics: Option<String>,
    pub at: i64,
}

const SELECT_DETAIL: &str = "SELECT id, user_id, interaction_id, parent_interaction_id, model,
    title, filename, edit_mode, prompt, lyrics, at
    FROM music_tracks";

fn map_detail(row: &Row<'_>) -> rusqlite::Result<TrackDetail> {
    Ok(TrackDetail {
        id: row.get(0)?,
        user_id: row.get(1)?,
        interaction_id: row.get(2)?,
        parent_interaction_id: row.get(3)?,
        model: row.get(4)?,
        title: row.get(5)?,
        filename: row.get(6)?,
        edit_mode: row.get(7)?,
        prompt: row.get(8)?,
        lyrics: row.get(9)?,
        at: row.get(10)?,
    })
}

/// Inserts a track and returns its autoincrement `#id`.
pub fn record(conn: &Connection, track: &TrackRecord) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO music_tracks
         (guild_id, channel_id, user_id, interaction_id, parent_interaction_id, model, title, filename, edit_mode, prompt, lyrics, usd, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            track.guild_id,
            track.channel_id,
            track.user_id,
            track.interaction_id,
            track.parent_interaction_id,
            track.model,
            track.title,
            track.filename,
            track.edit_mode,
            track.prompt,
            track.lyrics,
            track.usd,
            track.at,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// How many songs were generated since `since` (Unix seconds), and what they cost.
pub fn generated_since(conn: &Connection, since: i64) -> rusqlite::Result<(u64, f64)> {
    conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(usd), 0) FROM music_tracks WHERE at >= ?1",
        [since],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// How many songs were generated for `user` since `since`.
pub fn generated_for_since(conn: &Connection, user: u64, since: i64) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT COUNT(*) FROM music_tracks WHERE user_id = ?1 AND at >= ?2",
        params![user, since],
        |row| row.get(0),
    )
}

/// Most recent non-empty interaction ID generated in `channel_id`.
pub fn latest_in_channel(
    conn: &Connection,
    channel_id: u64,
) -> rusqlite::Result<Option<TrackDetail>> {
    conn.query_row(
        &format!(
            "{SELECT_DETAIL}
             WHERE channel_id = ?1 AND interaction_id != ''
             ORDER BY at DESC, id DESC
             LIMIT 1"
        ),
        [channel_id],
        map_detail,
    )
    .optional()
}

/// Looks up one track by its short `#id` within `channel_id`.
pub fn find_by_id(
    conn: &Connection,
    channel_id: u64,
    id: i64,
) -> rusqlite::Result<Option<TrackDetail>> {
    conn.query_row(
        &format!(
            "{SELECT_DETAIL}
             WHERE channel_id = ?1 AND id = ?2 AND interaction_id != ''
             LIMIT 1"
        ),
        params![channel_id, id],
        map_detail,
    )
    .optional()
}

/// Looks up one track by its Lyria `interaction_id` within `channel_id`.
pub fn find_by_interaction_id(
    conn: &Connection,
    channel_id: u64,
    interaction_id: &str,
) -> rusqlite::Result<Option<TrackDetail>> {
    conn.query_row(
        &format!(
            "{SELECT_DETAIL}
             WHERE channel_id = ?1 AND interaction_id = ?2
             ORDER BY at DESC, id DESC
             LIMIT 1"
        ),
        params![channel_id, interaction_id],
        map_detail,
    )
    .optional()
}

/// Finds the most recent track in `channel_id` matching a Discord attachment `filename`
/// (case-insensitive, stripping any `SPOILER_` prefix).
pub fn find_by_filename(
    conn: &Connection,
    channel_id: u64,
    filename: &str,
) -> rusqlite::Result<Option<TrackDetail>> {
    let bare = if filename.len() >= 8 && filename[..8].eq_ignore_ascii_case("SPOILER_") {
        &filename[8..]
    } else {
        filename
    };
    let spoiler = format!("SPOILER_{bare}");
    conn.query_row(
        &format!(
            "{SELECT_DETAIL}
             WHERE channel_id = ?1
               AND interaction_id != ''
               AND LOWER(filename) IN (LOWER(?2), LOWER(?3))
             ORDER BY at DESC, id DESC
             LIMIT 1"
        ),
        params![channel_id, bare, spoiler],
        map_detail,
    )
    .optional()
}

/// Recent tracks in `channel_id`, newest first.
pub fn recent_in_channel(
    conn: &Connection,
    channel_id: u64,
    limit: usize,
) -> rusqlite::Result<Vec<TrackDetail>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT_DETAIL}
         WHERE channel_id = ?1 AND interaction_id != ''
         ORDER BY at DESC, id DESC
         LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![channel_id, limit as i64], map_detail)?;
    rows.collect()
}

/// Recent tracks in the server (or for `user_id` in DMs), newest first, for `/dashboard`.
pub fn recent_for_scope(
    conn: &Connection,
    guild_id: Option<u64>,
    user_id: u64,
    limit: usize,
) -> rusqlite::Result<Vec<TrackDetail>> {
    let mut stmt = match guild_id {
        Some(_) => conn.prepare(&format!(
            "{SELECT_DETAIL}
             WHERE guild_id = ?1
             ORDER BY at DESC, id DESC
             LIMIT ?2"
        ))?,
        None => conn.prepare(&format!(
            "{SELECT_DETAIL}
             WHERE guild_id IS NULL AND user_id = ?1
             ORDER BY at DESC, id DESC
             LIMIT ?2"
        ))?,
    };
    let scope_id = guild_id.unwrap_or(user_id);
    let rows = stmt.query_map(params![scope_id, limit as i64], map_detail)?;
    rows.collect()
}

/// Total recorded tracks in the server (or for `user_id` in DMs), for `/dashboard`.
pub fn count_for_scope(
    conn: &Connection,
    guild_id: Option<u64>,
    user_id: u64,
) -> rusqlite::Result<usize> {
    let count: usize = match guild_id {
        Some(gid) => conn.query_row(
            "SELECT COUNT(*) FROM music_tracks WHERE guild_id = ?1",
            [gid],
            |row| row.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM music_tracks WHERE guild_id IS NULL AND user_id = ?1",
            [user_id],
            |row| row.get(0),
        )?,
    };
    Ok(count)
}

/// Looks up one track by `#id` within the server (or the caller's DMs), for `/dashboard`.
pub fn find_by_id_in_scope(
    conn: &Connection,
    guild_id: Option<u64>,
    user_id: u64,
    id: i64,
) -> rusqlite::Result<Option<TrackDetail>> {
    match guild_id {
        Some(gid) => conn
            .query_row(
                &format!(
                    "{SELECT_DETAIL}
                     WHERE guild_id = ?1 AND id = ?2
                     LIMIT 1"
                ),
                params![gid, id],
                map_detail,
            )
            .optional(),
        None => conn
            .query_row(
                &format!(
                    "{SELECT_DETAIL}
                     WHERE guild_id IS NULL AND user_id = ?1 AND id = ?2
                     LIMIT 1"
                ),
                params![user_id, id],
                map_detail,
            )
            .optional(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    #[test]
    fn counts_monthly_usage_and_resolves_tracks_by_latest_id_and_filename() {
        let conn = test_connection("music", MIGRATIONS);
        let mut ids = Vec::new();
        for (idx, (chan, user, at, id, filename, parent, edit_mode)) in [
            (10, 7, 50, "int_old", "old-track.mp3", None, None),
            (10, 7, 150, "int_first", "neon-rain.mp3", None, None),
            (
                10,
                8,
                200,
                "int_latest",
                "SPOILER_neon-rain-guitar.mp3",
                Some("int_first"),
                Some("inpaint"),
            ),
            (20, 7, 250, "int_other_chan", "neon-rain.mp3", None, None),
        ]
        .into_iter()
        .enumerate()
        {
            let row_id = record(
                &conn,
                &TrackRecord {
                    guild_id: Some(1),
                    channel_id: chan,
                    user_id: user,
                    interaction_id: id.into(),
                    parent_interaction_id: parent.map(str::to_string),
                    model: "lyria-4".into(),
                    title: Some(format!("track-{idx}")),
                    filename: Some(filename.into()),
                    edit_mode: edit_mode.map(str::to_string),
                    prompt: format!("prompt {idx}"),
                    lyrics: Some(format!("[Verse 1]\nLine {idx}")),
                    usd: 0.10,
                    at,
                },
            )
            .unwrap();
            ids.push(row_id);
        }

        let (count, usd) = generated_since(&conn, 100).unwrap();
        assert_eq!(count, 3);
        assert!((usd - 0.30).abs() < 1e-9);
        assert_eq!(generated_since(&conn, 500).unwrap(), (0, 0.0));
        assert_eq!(generated_for_since(&conn, 7, 100).unwrap(), 2);
        assert_eq!(generated_for_since(&conn, 8, 100).unwrap(), 1);
        assert_eq!(generated_for_since(&conn, 9, 0).unwrap(), 0);

        let latest = latest_in_channel(&conn, 10).unwrap().unwrap();
        assert_eq!(latest.interaction_id, "int_latest");
        assert_eq!(latest.parent_interaction_id.as_deref(), Some("int_first"));
        assert_eq!(latest.edit_mode.as_deref(), Some("inpaint"));
        assert!(latest_in_channel(&conn, 999).unwrap().is_none());

        // Scoped by channel: channel 20's ID cannot be looked up from channel 10.
        assert_eq!(
            find_by_id(&conn, 10, ids[1])
                .unwrap()
                .unwrap()
                .interaction_id,
            "int_first"
        );
        assert!(find_by_id(&conn, 10, ids[3]).unwrap().is_none());

        // Filename matching works with or without SPOILER_ prefix and is channel-scoped.
        assert_eq!(
            find_by_filename(&conn, 10, "neon-rain.mp3")
                .unwrap()
                .unwrap()
                .interaction_id,
            "int_first"
        );
        assert_eq!(
            find_by_filename(&conn, 10, "neon-rain-guitar.mp3")
                .unwrap()
                .unwrap()
                .interaction_id,
            "int_latest"
        );
        assert_eq!(
            find_by_filename(&conn, 20, "neon-rain.mp3")
                .unwrap()
                .unwrap()
                .interaction_id,
            "int_other_chan"
        );

        let recent = recent_in_channel(&conn, 10, 2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].interaction_id, "int_latest");
        assert_eq!(recent[1].interaction_id, "int_first");

        // Case-insensitive spoiler prefix lookup & index usage via EXPLAIN QUERY PLAN.
        assert_eq!(
            find_by_filename(&conn, 10, "spoiler_neon-rain.mp3")
                .unwrap()
                .unwrap()
                .interaction_id,
            "int_first"
        );
        for extra in 0..50 {
            record(
                &conn,
                &TrackRecord {
                    guild_id: Some(1),
                    channel_id: 10,
                    user_id: 7,
                    interaction_id: format!("int_extra_{extra}"),
                    parent_interaction_id: None,
                    model: "lyria-4".into(),
                    title: None,
                    filename: Some(format!("other-{extra}.mp3")),
                    edit_mode: None,
                    prompt: "prompt".into(),
                    lyrics: None,
                    usd: 0.10,
                    at: 300 + extra,
                },
            )
            .unwrap();
        }
        conn.execute_batch("ANALYZE;").unwrap();
        let mut plan_stmt = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {SELECT_DETAIL}
                 WHERE channel_id = ?1
                   AND interaction_id != ''
                   AND LOWER(filename) IN (LOWER(?2), LOWER(?3))
                 ORDER BY at DESC, id DESC
                 LIMIT 1"
            ))
            .unwrap();
        let plan_lines: Vec<String> = plan_stmt
            .query_map(
                params![10u64, "neon-rain.mp3", "SPOILER_neon-rain.mp3"],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let joined = plan_lines.join(" | ");
        assert!(
            joined.contains("music_tracks_channel_lower_fn"),
            "expected music_tracks_channel_lower_fn in query plan: {joined}"
        );
    }
}
