//! Older messages with the same links or pictures, and the snails counted.

use std::collections::HashMap;

use rusqlite::{Connection, params, params_from_iter};

use crate::features::snails::fingerprint::{
    Fingerprint, HASH_BYTES, HASHES, MATCH_DISTANCE, distance,
};

/// A stored message.
#[derive(Debug, Clone, PartialEq)]
pub struct Posted {
    pub message: u64,
    pub channel: u64,
    pub author: u64,
}

/// Older messages in the server with one of these link keys.
pub fn same_links(
    conn: &Connection,
    guild: u64,
    keys: &[String],
    before: u64,
) -> rusqlite::Result<Vec<Posted>> {
    let mut found = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT m.message_id, m.channel_id, m.author_id
         FROM snail_links l JOIN snail_messages m USING (message_id)
         WHERE l.guild_id = ?1 AND l.key = ?2 AND l.message_id < ?3
         ORDER BY l.message_id",
    )?;
    for key in keys {
        let rows = stmt.query_map(params![guild, key, before], |row| {
            Ok(Posted {
                message: row.get(0)?,
                channel: row.get(1)?,
                author: row.get(2)?,
            })
        })?;
        for row in rows {
            let posted = row?;
            if !found.contains(&posted) {
                found.push(posted);
            }
        }
    }
    Ok(found)
}

/// A stored picture that is close to one of the pictures being checked.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub posted: Posted,
    pub position: usize,
    /// Which of the checked pictures it is close to.
    pub checked: usize,
    pub distance: u32,
}

/// A stored picture that matched by fingerprint distance before resolving `snail_messages`.
#[derive(Debug, Clone)]
pub struct CandidateMatch {
    pub message: u64,
    pub position: usize,
    /// Which of the checked pictures it is close to.
    pub checked: usize,
    pub distance: u32,
}

/// A stored picture as [`pictures_after`] reads it, for comparing (join-deferred).
#[derive(Debug, Clone)]
pub struct ScannedFingerprint {
    pub message: u64,
    pub position: usize,
    pub fp: Fingerprint,
}

/// Keyset pagination cursor `(aspect, message_id, position)` for [`pictures_after`].
pub type PictureCursor = (f64, u64, i64);

/// How many stored pictures [`pictures_after`] reads per call, so other database work can
/// run in between on a big server. (About 2.6 KB each, so a chunk is about 13 MB.)
pub const SCAN_CHUNK: i64 = 5_000;

/// One chunk of the server's pictures older than message `before` within `(cursor, max_aspect]`:
/// uses keyset pagination on `(aspect, message_id, position)` so SQLite reads
/// `snail_pictures_guild_aspect` directly without joining `snail_messages` or sorting.
/// Start each interval with `cursor = (interval_min as f64, 0, -1)`.
pub fn pictures_after(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
) -> rusqlite::Result<(Vec<ScannedFingerprint>, Option<PictureCursor>)> {
    pictures_after_limit(conn, guild, before, max_aspect, cursor, SCAN_CHUNK)
}

fn pictures_after_limit(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
    limit: i64,
) -> rusqlite::Result<(Vec<ScannedFingerprint>, Option<PictureCursor>)> {
    let mut stmt = conn.prepare_cached(
        "SELECT message_id, position, aspect, hashes
         FROM snail_pictures
         WHERE guild_id = ?1
           AND (aspect, message_id, position) > (?2, ?3, ?4)
           AND aspect <= ?5
           AND message_id < ?6
         ORDER BY aspect, message_id, position
         LIMIT ?7",
    )?;
    let mut rows = stmt.query(params![
        guild,
        cursor.0,
        cursor.1,
        cursor.2,
        max_aspect as f64,
        before,
        limit
    ])?;
    let mut found = Vec::new();
    let (mut last, mut count) = (cursor, 0);
    while let Some(row) = rows.next()? {
        let message: u64 = row.get(0)?;
        let position_i64: i64 = row.get(1)?;
        let aspect_f64: f64 = row.get(2)?;
        last = (aspect_f64, message, position_i64);
        count += 1;
        let hashes: Vec<u8> = row.get(3)?;
        if hashes.len() != HASHES * HASH_BYTES {
            continue;
        }
        found.push(ScannedFingerprint {
            message,
            position: position_i64 as usize,
            fp: Fingerprint {
                aspect: aspect_f64 as f32,
                hashes,
            },
        });
    }
    let next = (count == limit).then_some(last);
    Ok((found, next))
}

/// Resolves `channel_id` and `author_id` from `snail_messages` in batched `IN (...)` queries.
pub fn resolve_posts(
    conn: &Connection,
    message_ids: &[u64],
) -> rusqlite::Result<HashMap<u64, Posted>> {
    const CHUNK_SIZE: usize = 500;
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unique_ids = message_ids.to_vec();
    unique_ids.sort_unstable();
    unique_ids.dedup();

    let mut posts = HashMap::with_capacity(unique_ids.len());
    for chunk in unique_ids.chunks(CHUNK_SIZE) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT message_id, channel_id, author_id FROM snail_messages WHERE message_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |row| {
            Ok(Posted {
                message: row.get(0)?,
                channel: row.get(1)?,
                author: row.get(2)?,
            })
        })?;
        for row in rows {
            let posted = row?;
            posts.insert(posted.message, posted);
        }
    }
    Ok(posts)
}

/// All stored pictures within [`MATCH_DISTANCE`] of any of `checked` (no pre-truncation).
/// Pure CPU work: run it on a blocking thread for a big chunk.
pub fn close_to(checked: &[Fingerprint], stored: &[ScannedFingerprint]) -> Vec<CandidateMatch> {
    let mut found = Vec::new();
    for row in stored {
        for (i, fp) in checked.iter().enumerate() {
            let d = distance(fp, &row.fp);
            if d <= MATCH_DISTANCE {
                found.push(CandidateMatch {
                    message: row.message,
                    position: row.position,
                    checked: i,
                    distance: d,
                });
            }
        }
    }
    found
}

/// A new message that turned out to be a snail.
#[derive(Debug, Clone)]
pub struct Catch {
    pub guild: u64,
    pub message: u64,
    pub channel: u64,
    pub author: u64,
    /// When it was posted, in unix seconds.
    pub at: i64,
    /// The earlier post it repeated.
    pub original: Posted,
}

/// Notes that a new message was a snail.
pub fn record_caught(conn: &Connection, catch: &Catch) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO snail_caught
            (message_id, guild_id, author_id, caught_at, channel_id, original_id,
             original_channel_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            catch.message,
            catch.guild,
            catch.author,
            catch.at,
            catch.channel,
            catch.original.message,
            catch.original.channel
        ],
    )?;
    Ok(())
}

/// A counted snail, for `/snails recent`.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentCatch {
    pub message: u64,
    /// None for snails counted before channels were saved, if the message is gone too.
    pub channel: Option<u64>,
    pub author: u64,
    pub at: i64,
    /// The earlier post it repeated: (channel, message). None for snails counted before
    /// this was saved.
    pub original: Option<(u64, u64)>,
}

/// The server's most recent snails, newest first, at most `limit`. Older rows have no
/// channel saved, so it is looked up in the saved messages instead.
#[cfg(test)]
pub fn recent_caught(
    conn: &Connection,
    guild: u64,
    limit: usize,
) -> rusqlite::Result<Vec<RecentCatch>> {
    recent_caught_matching(conn, guild, limit, |_| true)
}

/// Like [`recent_caught`], keeping only rows for which `allowed` returns true (used to
/// hide snails from channels where snails is turned off).
pub fn recent_caught_matching(
    conn: &Connection,
    guild: u64,
    limit: usize,
    mut allowed: impl FnMut(&RecentCatch) -> bool,
) -> rusqlite::Result<Vec<RecentCatch>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT c.message_id, COALESCE(c.channel_id, m.channel_id), c.author_id, c.caught_at,
                c.original_channel_id, c.original_id
         FROM snail_caught c
         LEFT JOIN snail_messages m ON m.message_id = c.message_id
         WHERE c.guild_id = ?1
         ORDER BY c.caught_at DESC, c.message_id DESC",
    )?;
    let mut rows = stmt.query([guild])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let original_channel: Option<u64> = row.get(4)?;
        let original_message: Option<u64> = row.get(5)?;
        let catch = RecentCatch {
            message: row.get(0)?,
            channel: row.get(1)?,
            author: row.get(2)?,
            at: row.get(3)?,
            original: original_channel.zip(original_message),
        };
        if allowed(&catch) {
            found.push(catch);
            if found.len() >= limit {
                break;
            }
        }
    }
    Ok(found)
}

/// Clears the server's counted snails, for a fresh leaderboard. The saved links and pictures
/// stay, so later reposts of older posts still count. Returns how many were cleared.
pub fn reset_caught(conn: &Connection, guild: u64) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM snail_caught WHERE guild_id = ?1", [guild])
}

/// Whether a message was already counted as a snail.
pub fn is_caught(conn: &Connection, message: u64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM snail_caught WHERE message_id = ?1)",
        [message],
        |row| row.get(0),
    )
}

/// Snails caught since `since`, in every server.
pub fn caught_since(conn: &Connection, since: i64) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT count(*) FROM snail_caught WHERE caught_at >= ?1",
        [since],
        |row| row.get(0),
    )
}

/// The server's top snailers since `since` (0 for all time): (author, snails), most first,
/// at most `limit`.
pub fn top_snailers(
    conn: &Connection,
    guild: u64,
    since: i64,
    limit: usize,
) -> rusqlite::Result<Vec<(u64, u64)>> {
    let mut stmt = conn.prepare(
        "SELECT author_id, count(*) AS snails FROM snail_caught
         WHERE guild_id = ?1 AND caught_at >= ?2
         GROUP BY author_id ORDER BY snails DESC, author_id LIMIT ?3",
    )?;
    stmt.query_map(params![guild, since, limit as i64], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    #[test]
    fn leaderboard_counts_per_server() {
        let conn = test_connection("snails", MIGRATIONS);
        // Author 7 caught twice in server 1, once long ago; author 8 once; server 2 apart.
        for (message, guild, author, at) in [
            (1, 1, 7, 1000),
            (2, 1, 7, 2000),
            (3, 1, 7, 10),
            (4, 1, 8, 2000),
            (5, 2, 9, 2000),
        ] {
            record_caught(&conn, &catch(guild, message, author, at)).unwrap();
        }
        assert_eq!(top_snailers(&conn, 1, 0, 10).unwrap(), [(7, 3), (8, 1)]);
        assert_eq!(top_snailers(&conn, 1, 500, 10).unwrap(), [(7, 2), (8, 1)]);
        assert_eq!(top_snailers(&conn, 1, 0, 1).unwrap(), [(7, 3)]);
        assert_eq!(top_snailers(&conn, 2, 0, 10).unwrap(), [(9, 1)]);
        assert!(top_snailers(&conn, 1, 5000, 10).unwrap().is_empty());
    }
    use crate::features::snails::fingerprint::aspect_bounds;
    use crate::features::snails::store::testing::*;
    // The rest of the store, which some of these tests use too.
    use crate::features::snails::store::*;

    #[test]
    fn links_and_pictures() {
        let mut conn = test_connection("snails", MIGRATIONS);
        save_now(&mut conn, &indexed(5, &["x:1"], vec![fp(0)]), 0);
        save_now(
            &mut conn,
            &indexed(7, &["x:1", "youtube:a"], vec![fp(0b1111)]),
            0,
        );
        // Nothing to store: not saved.
        save_now(&mut conn, &indexed(8, &[], vec![]), 0);
        assert!(is_indexed(&conn, 5).unwrap());
        assert!(!is_indexed(&conn, 8).unwrap());

        let keys = vec!["x:1".to_string()];
        let older = same_links(&conn, 1, &keys, 9).unwrap();
        assert_eq!(older.iter().map(|p| p.message).collect::<Vec<_>>(), [5, 7]);
        // Only older messages, only this server.
        assert_eq!(same_links(&conn, 1, &keys, 7).unwrap().len(), 1);
        assert!(same_links(&conn, 2, &keys, 9).unwrap().is_empty());

        // fp(0) vs fp(0b1111): 4 bits per byte differ, far over the limit.
        let (min_a, max_a) = aspect_bounds(1.0);
        let (stored, next) = pictures_after(&conn, 1, 9, max_a, (min_a as f64, 0, -1)).unwrap();
        assert_eq!(next, None);
        assert_eq!(stored.len(), 2);
        let found = close_to(&[fp(0)], &stored);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].message, found[0].distance), (5, 0));
        let posts = resolve_posts(&conn, &[found[0].message]).unwrap();
        assert_eq!(posts[&5].channel, 10);

        forget(&conn, 5).unwrap();
        assert!(
            same_links(&conn, 1, &keys, 9)
                .unwrap()
                .iter()
                .all(|p| p.message == 7)
        );
        let (stored, _) = pictures_after(&conn, 1, 9, max_a, (min_a as f64, 0, -1)).unwrap();
        assert!(close_to(&[fp(0)], &stored).is_empty());
    }

    #[test]
    fn pictures_after_filters_aspect_paginates_keyset_and_uses_index() {
        let mut conn = test_connection("snails", MIGRATIONS);
        let pic = |aspect: f32, byte: u8| Fingerprint {
            aspect,
            hashes: vec![byte; HASHES * HASH_BYTES],
        };
        // Synthetic low message_id=1 at position 0 must not be skipped by initial cursor.
        save_now(
            &mut conn,
            &indexed(1, &[], vec![pic(1.0, 1), pic(1.0, 2)]),
            0,
        );
        save_now(&mut conn, &indexed(2, &[], vec![pic(1.05, 3)]), 0);
        // Outside square aspect bounds (tall portrait & wide panorama).
        save_now(
            &mut conn,
            &indexed(3, &[], vec![pic(0.3, 4), pic(3.5, 5)]),
            0,
        );

        let (min_a, max_a) = aspect_bounds(1.0);
        let mut cursor = (min_a as f64, 0, -1);
        let mut scanned = Vec::new();
        loop {
            let (chunk, next) = pictures_after_limit(&conn, 1, 100, max_a, cursor, 2).unwrap();
            scanned.extend(chunk);
            match next {
                Some(c) => cursor = c,
                None => break,
            }
        }
        let got: Vec<(u64, usize)> = scanned.iter().map(|s| (s.message, s.position)).collect();
        assert_eq!(got, [(1, 0), (1, 1), (2, 0)]);

        // EXPLAIN QUERY PLAN must use snail_pictures_guild_aspect without SCAN or TEMP B-TREE.
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT message_id, position, aspect, hashes
                 FROM snail_pictures
                 WHERE guild_id = ?1
                   AND (aspect, message_id, position) > (?2, ?3, ?4)
                   AND aspect <= ?5
                   AND message_id < ?6
                 ORDER BY aspect, message_id, position
                 LIMIT ?7",
            )
            .unwrap();
        let details: Vec<String> = stmt
            .query_map(
                params![
                    1u64,
                    min_a as f64,
                    0u64,
                    -1i64,
                    max_a as f64,
                    100u64,
                    5000i64
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined = details.join(" | ");
        assert!(
            joined.contains("snail_pictures_guild_aspect"),
            "expected snail_pictures_guild_aspect in query plan: {joined}"
        );
        assert!(
            !joined.contains("SCAN "),
            "unexpected table scan in query plan: {joined}"
        );
        assert!(
            !joined.contains("TEMP B-TREE"),
            "unexpected temp B-tree sort in query plan: {joined}"
        );
    }

    #[test]
    fn resolve_posts_handles_empty_missing_and_large_batches() {
        let mut conn = test_connection("snails", MIGRATIONS);
        assert!(resolve_posts(&conn, &[]).unwrap().is_empty());

        let tx = conn.transaction().unwrap();
        for id in 1..=600u64 {
            let found = indexed(id, &["x:1"], vec![]);
            save(&tx, &found, 0).unwrap();
        }
        tx.commit().unwrap();

        let mut ids: Vec<u64> = (1..=600).collect();
        ids.push(999_999);
        ids.push(1); // duplicate
        let resolved = resolve_posts(&conn, &ids).unwrap();
        assert_eq!(resolved.len(), 600);
        assert_eq!(resolved[&1].author, 101);
        assert_eq!(resolved[&600].author, 700);
        assert!(!resolved.contains_key(&999_999));
    }

    #[test]
    fn counts_caught_snails() {
        let conn = test_connection("snails", MIGRATIONS);
        record_caught(&conn, &catch(1, 10, 100, 1_000)).unwrap();
        record_caught(&conn, &catch(1, 11, 100, 5_000)).unwrap();
        // The same message counts once.
        record_caught(&conn, &catch(1, 11, 100, 5_000)).unwrap();
        assert_eq!(caught_since(&conn, 0).unwrap(), 2);
        assert!(is_caught(&conn, 11).unwrap() && !is_caught(&conn, 12).unwrap());
        assert_eq!(caught_since(&conn, 2_000).unwrap(), 1);
    }

    #[test]
    fn reset_clears_one_server() {
        let mut conn = test_connection("snails", MIGRATIONS);
        save_now(&mut conn, &indexed(5, &["x:1"], vec![]), 0);
        record_caught(&conn, &catch(1, 10, 100, 1_000)).unwrap();
        record_caught(&conn, &catch(1, 11, 101, 1_000)).unwrap();
        record_caught(&conn, &catch(2, 12, 100, 1_000)).unwrap();
        assert_eq!(reset_caught(&conn, 1).unwrap(), 2);
        assert!(top_snailers(&conn, 1, 0, 10).unwrap().is_empty());
        assert_eq!(top_snailers(&conn, 2, 0, 10).unwrap(), [(100, 1)]);
        // The index stays.
        assert!(is_indexed(&conn, 5).unwrap());
    }

    #[test]
    fn recent_snails_newest_first() {
        let mut conn = test_connection("snails", MIGRATIONS);
        record_caught(&conn, &catch(1, 10, 100, 1_000)).unwrap();
        record_caught(&conn, &catch(1, 11, 101, 3_000)).unwrap();
        record_caught(&conn, &catch(2, 12, 100, 2_000)).unwrap();
        // A snail counted before channels were saved: its channel comes from the saved
        // message, and there's no original.
        save_now(&mut conn, &indexed(5, &["x:1"], vec![]), 0);
        conn.execute(
            "INSERT INTO snail_caught (message_id, guild_id, author_id, caught_at)
             VALUES (5, 1, 105, 2000)",
            [],
        )
        .unwrap();

        let recent = recent_caught(&conn, 1, 10).unwrap();
        let order: Vec<u64> = recent.iter().map(|c| c.message).collect();
        assert_eq!(order, [11, 5, 10]);
        assert_eq!(
            recent[0],
            RecentCatch {
                message: 11,
                channel: Some(20),
                author: 101,
                at: 3_000,
                original: Some((10, 1)),
            }
        );
        assert_eq!((recent[1].channel, recent[1].original), (Some(10), None));
        assert_eq!(recent_caught(&conn, 1, 1).unwrap().len(), 1);
    }
}
