//! Tracks generated with Lyria 4, for monthly limits, status stats, and multi-turn edits.

use rusqlite::{Connection, OptionalExtension as _, params};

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
];

/// One generated or edited song.
pub struct TrackRecord {
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub user_id: u64,
    pub interaction_id: String,
    pub parent_interaction_id: Option<String>,
    pub model: String,
    pub title: Option<String>,
    pub prompt: String,
    pub lyrics: Option<String>,
    pub usd: f64,
    pub at: i64,
}

/// Summary of the most recent Lyria 4 track in a channel (for `previous_track_id: "latest"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentTrack {
    pub interaction_id: String,
    pub title: Option<String>,
    pub prompt: String,
}

pub fn record(conn: &Connection, track: &TrackRecord) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO music_tracks
         (guild_id, channel_id, user_id, interaction_id, parent_interaction_id, model, title, prompt, lyrics, usd, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            track.guild_id,
            track.channel_id,
            track.user_id,
            track.interaction_id,
            track.parent_interaction_id,
            track.model,
            track.title,
            track.prompt,
            track.lyrics,
            track.usd,
            track.at,
        ],
    )?;
    Ok(())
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

/// Most recent non-empty interaction ID generated in `channel_id`, for `"latest"` edits.
pub fn latest_in_channel(
    conn: &Connection,
    channel_id: u64,
) -> rusqlite::Result<Option<RecentTrack>> {
    conn.query_row(
        "SELECT interaction_id, title, prompt
         FROM music_tracks
         WHERE channel_id = ?1 AND interaction_id != ''
         ORDER BY at DESC, id DESC
         LIMIT 1",
        [channel_id],
        |row| {
            Ok(RecentTrack {
                interaction_id: row.get(0)?,
                title: row.get(1)?,
                prompt: row.get(2)?,
            })
        },
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    #[test]
    fn counts_monthly_usage_and_finds_latest_track_in_channel() {
        let conn = test_connection("music", MIGRATIONS);
        for (idx, (chan, user, at, id)) in [
            (10, 7, 50, "int_old"),
            (10, 7, 150, "int_first"),
            (10, 8, 200, "int_latest"),
            (20, 7, 250, "int_other_chan"),
        ]
        .into_iter()
        .enumerate()
        {
            record(
                &conn,
                &TrackRecord {
                    guild_id: Some(1),
                    channel_id: chan,
                    user_id: user,
                    interaction_id: id.into(),
                    parent_interaction_id: None,
                    model: "lyria-4".into(),
                    title: Some(format!("track-{idx}")),
                    prompt: format!("prompt {idx}"),
                    lyrics: None,
                    usd: 0.10,
                    at,
                },
            )
            .unwrap();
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
        assert_eq!(latest.title.as_deref(), Some("track-2"));
        assert!(latest_in_channel(&conn, 999).unwrap().is_none());
    }
}
