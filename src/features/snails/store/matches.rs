//! Older messages with the same links or pictures, and the snails counted.

use std::cell::RefCell;
use std::collections::HashMap;

use rusqlite::{Connection, params, params_from_iter};

use super::decode_crops_into;
use crate::features::snails::fingerprint::{
    CROPS_BYTES, Fingerprint, HASH_BYTES, MATCH_DISTANCE, crops_might_match_aspect,
    distance_checked_against_hash0, distance_whole_against_crops,
};
#[cfg(test)]
use crate::features::snails::fingerprint::{HASHES, distance};

thread_local! {
    static DECOMP_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; CROPS_BYTES]);
}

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
    let mut stmt = conn.prepare_cached(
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
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct ScannedFingerprint {
    pub message: u64,
    pub position: usize,
    pub fp: Fingerprint,
}

/// Pass 1 stored row: compact 32-byte `hash0` from `snail_pictures`.
#[derive(Debug, Clone)]
pub struct ScannedHash0 {
    pub message: u64,
    pub position: usize,
    pub aspect: f32,
    pub hash0: [u8; HASH_BYTES],
}

/// Pass 2 stored row: `zstd`-compressed crop hashes from `snail_picture_crops`.
#[derive(Debug, Clone)]
pub struct ScannedCrops {
    pub message: u64,
    pub position: usize,
    pub aspect: f32,
    pub crops: Vec<u8>,
}

/// Keyset pagination cursor `(aspect, message_id, position)` for [`hash0_after`] / [`crops_after`].
pub type PictureCursor = (f64, u64, i64);

/// How many stored pictures each keyset page reads per call, so other database work can
/// run in between on a big server.
pub const SCAN_CHUNK: i64 = 5_000;

/// Pass 1: one chunk of `hash0` rows older than `before` within `(cursor, max_aspect]`,
/// reading `snail_pictures_guild_aspect` directly without reading crop blobs or joining
/// `snail_messages`.
pub fn hash0_after(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
) -> rusqlite::Result<(Vec<ScannedHash0>, Option<PictureCursor>)> {
    hash0_after_limit(conn, guild, before, max_aspect, cursor, SCAN_CHUNK)
}

fn hash0_after_limit(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
    limit: i64,
) -> rusqlite::Result<(Vec<ScannedHash0>, Option<PictureCursor>)> {
    let mut stmt = conn.prepare_cached(
        "SELECT message_id, position, aspect, hash0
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
        let hash0_vec: Vec<u8> = row.get(3)?;
        let Ok(hash0) = <[u8; HASH_BYTES]>::try_from(hash0_vec.as_slice()) else {
            continue;
        };
        found.push(ScannedHash0 {
            message,
            position: position_i64 as usize,
            aspect: aspect_f64 as f32,
            hash0,
        });
    }
    let next = (count == limit).then_some(last);
    Ok((found, next))
}

/// Pass 2: one chunk of compressed crop rows older than `before` within `(cursor, max_aspect]`,
/// reading `snail_picture_crops_guild_aspect` directly.
pub fn crops_after(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
) -> rusqlite::Result<(Vec<ScannedCrops>, Option<PictureCursor>)> {
    crops_after_limit(conn, guild, before, max_aspect, cursor, SCAN_CHUNK)
}

fn crops_after_limit(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
    limit: i64,
) -> rusqlite::Result<(Vec<ScannedCrops>, Option<PictureCursor>)> {
    let mut stmt = conn.prepare_cached(
        "SELECT message_id, position, aspect, crops
         FROM snail_picture_crops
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
        let crops: Vec<u8> = row.get(3)?;
        found.push(ScannedCrops {
            message,
            position: position_i64 as usize,
            aspect: aspect_f64 as f32,
            crops,
        });
    }
    let next = (count == limit).then_some(last);
    Ok((found, next))
}

#[cfg(test)]
pub fn pictures_after(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
) -> rusqlite::Result<(Vec<ScannedFingerprint>, Option<PictureCursor>)> {
    pictures_after_limit(conn, guild, before, max_aspect, cursor, SCAN_CHUNK)
}

#[cfg(test)]
fn pictures_after_limit(
    conn: &Connection,
    guild: u64,
    before: u64,
    max_aspect: f32,
    cursor: PictureCursor,
    limit: i64,
) -> rusqlite::Result<(Vec<ScannedFingerprint>, Option<PictureCursor>)> {
    let mut stmt = conn.prepare_cached(
        "SELECT p.message_id, p.position, p.aspect, p.hash0, c.crops
         FROM snail_pictures p
         LEFT JOIN snail_picture_crops c
             ON c.message_id = p.message_id AND c.position = p.position
         WHERE p.guild_id = ?1
           AND (p.aspect, p.message_id, p.position) > (?2, ?3, ?4)
           AND p.aspect <= ?5
           AND p.message_id < ?6
         ORDER BY p.aspect, p.message_id, p.position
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
    let mut crops_buf = vec![0u8; CROPS_BYTES];
    while let Some(row) = rows.next()? {
        let message: u64 = row.get(0)?;
        let position_i64: i64 = row.get(1)?;
        let aspect_f64: f64 = row.get(2)?;
        last = (aspect_f64, message, position_i64);
        count += 1;
        let hash0: Vec<u8> = row.get(3)?;
        let Some(crops_blob) = row.get::<_, Option<Vec<u8>>>(4)? else {
            continue;
        };
        if hash0.len() != HASH_BYTES || !decode_crops_into(&crops_blob, &mut crops_buf) {
            continue;
        }
        let mut hashes = Vec::with_capacity(HASHES * HASH_BYTES);
        hashes.extend_from_slice(&hash0);
        hashes.extend_from_slice(&crops_buf);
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

/// Pass 1 CPU check: compares all 81 hashes of each checked picture against stored `hash0`.
pub fn close_to_hash0(checked: &[Fingerprint], stored: &[ScannedHash0]) -> Vec<CandidateMatch> {
    let mut found = Vec::new();
    for row in stored {
        for (i, fp) in checked.iter().enumerate() {
            let d = distance_checked_against_hash0(fp, row.aspect, &row.hash0);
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

/// Pass 2 CPU check: compares `checked[i][0]` against stored compressed `crops` using a
/// thread-local 2,560-byte decompression buffer, skipping rows with incompatible crop ratios
/// or where Pass 1 already achieved distance `0`, and returning new or tighter (`d2 < d1`)
/// candidate matches.
pub fn close_to_crops(
    checked: &[Fingerprint],
    stored: &[ScannedCrops],
    pass1_best: &HashMap<(u64, usize, usize), u32>,
) -> Vec<CandidateMatch> {
    let mut found = Vec::new();
    if checked.is_empty() || stored.is_empty() {
        return found;
    }
    let mut eligible: Vec<usize> = Vec::with_capacity(checked.len());
    DECOMP_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() != CROPS_BYTES {
            buf.resize(CROPS_BYTES, 0);
        }
        for row in stored {
            eligible.clear();
            for (i, fp) in checked.iter().enumerate() {
                if pass1_best.get(&(row.message, row.position, i)) == Some(&0) {
                    continue;
                }
                if crops_might_match_aspect(fp.aspect, row.aspect) {
                    eligible.push(i);
                }
            }
            if eligible.is_empty() {
                continue;
            }
            if !decode_crops_into(&row.crops, &mut buf) {
                continue;
            }
            for &i in &eligible {
                let d2 = distance_whole_against_crops(&checked[i], row.aspect, &buf);
                if d2 <= MATCH_DISTANCE {
                    let prev = pass1_best.get(&(row.message, row.position, i)).copied();
                    if prev.is_none_or(|d1| d2 < d1) {
                        found.push(CandidateMatch {
                            message: row.message,
                            position: row.position,
                            checked: i,
                            distance: d2,
                        });
                    }
                }
            }
        }
    });
    found
}

/// All stored pictures within [`MATCH_DISTANCE`] of any of `checked` (no pre-truncation).
/// Pure CPU work: run it on a blocking thread for a big chunk.
#[cfg(test)]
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
    conn.prepare_cached(
        "INSERT OR IGNORE INTO snail_caught
            (message_id, guild_id, author_id, caught_at, channel_id, original_id,
             original_channel_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        catch.message,
        catch.guild,
        catch.author,
        catch.at,
        catch.channel,
        catch.original.message,
        catch.original.channel
    ])?;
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
/// hide snails from channels where snails is turned off), optionally filtered by `author`
/// in SQL.
pub fn recent_caught_matching(
    conn: &Connection,
    guild: u64,
    limit: usize,
    allowed: impl FnMut(&RecentCatch) -> bool,
) -> rusqlite::Result<Vec<RecentCatch>> {
    recent_caught_matching_author(conn, guild, None, limit, allowed)
}

/// Like [`recent_caught_matching`], filtering by `author_id` in SQL when `author` is `Some`.
pub fn recent_caught_matching_author(
    conn: &Connection,
    guild: u64,
    author: Option<u64>,
    limit: usize,
    mut allowed: impl FnMut(&RecentCatch) -> bool,
) -> rusqlite::Result<Vec<RecentCatch>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT c.message_id, COALESCE(c.channel_id, m.channel_id), c.author_id, c.caught_at,
                c.original_channel_id, c.original_id
         FROM snail_caught c
         LEFT JOIN snail_messages m ON m.message_id = c.message_id
         WHERE c.guild_id = ?1 AND (?2 IS NULL OR c.author_id = ?2)
         ORDER BY c.caught_at DESC, c.message_id DESC",
    )?;
    let mut rows = stmt.query(params![guild, author])?;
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
    conn.prepare_cached("DELETE FROM snail_caught WHERE guild_id = ?1")?
        .execute([guild])
}

/// One row from `snail_caught` to check during the one-time reply-link cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaughtCandidate {
    pub message: u64,
    pub guild: u64,
    pub channel: u64,
    pub original: Option<u64>,
}

/// What to do with a checked `snail_caught` row while advancing the reply-link cleanup cursor.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplyCleanupAction {
    Keep,
    Remove,
    UpdateOriginal(Posted),
}

/// Current cursor of the one-time reply-link cleanup (`Some(after_message_id)` while
/// pending, `None` once finished).
pub fn reply_cleanup_cursor(conn: &Connection) -> rusqlite::Result<Option<u64>> {
    match conn
        .prepare_cached("SELECT after_message_id FROM snail_reply_cleanup LIMIT 1")?
        .query_row([], |row| row.get::<_, u64>(0))
    {
        Ok(cursor) => Ok(Some(cursor)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Next batch of caught snails with `message_id > after` that have a known channel and
/// saved links or pictures (deleted messages are no longer in `snail_links`/`snail_pictures`
/// and would 404 on Discord).
pub fn caught_for_reply_cleanup(
    conn: &Connection,
    after: u64,
    limit: usize,
) -> rusqlite::Result<Vec<CaughtCandidate>> {
    let mut stmt = conn.prepare_cached(
        "SELECT c.message_id, c.guild_id, COALESCE(c.channel_id, m.channel_id), c.original_id
         FROM snail_caught c
         LEFT JOIN snail_messages m USING (message_id)
         WHERE c.message_id > ?1
           AND COALESCE(c.channel_id, m.channel_id) IS NOT NULL
           AND (
               EXISTS (SELECT 1 FROM snail_links l WHERE l.message_id = c.message_id)
               OR EXISTS (SELECT 1 FROM snail_pictures p WHERE p.message_id = c.message_id)
           )
         ORDER BY c.message_id
         LIMIT ?2",
    )?;
    stmt.query_map(params![after, limit as i64], |row| {
        Ok(CaughtCandidate {
            message: row.get(0)?,
            guild: row.get(1)?,
            channel: row.get(2)?,
            original: row.get(3)?,
        })
    })?
    .collect()
}

/// Applies `action` to `snail_caught` for `message` and advances the reply-link cleanup
/// cursor in a single transaction.
pub fn advance_reply_cleanup(
    conn: &mut Connection,
    message: u64,
    action: ReplyCleanupAction,
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    match action {
        ReplyCleanupAction::Keep => {}
        ReplyCleanupAction::Remove => {
            tx.prepare_cached("DELETE FROM snail_caught WHERE message_id = ?1")?
                .execute([message])?;
        }
        ReplyCleanupAction::UpdateOriginal(orig) => {
            tx.prepare_cached(
                "UPDATE snail_caught
                 SET original_id = ?2, original_channel_id = ?3
                 WHERE message_id = ?1",
            )?
            .execute(params![message, orig.message, orig.channel])?;
        }
    }
    tx.prepare_cached("UPDATE snail_reply_cleanup SET after_message_id = ?1")?
        .execute([message])?;
    tx.commit()
}

/// Marks the one-time reply-link cleanup finished so later restarts skip it.
pub fn finish_reply_cleanup(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM snail_reply_cleanup", [])?;
    Ok(())
}

/// Whether a message was already counted as a snail.
pub fn is_caught(conn: &Connection, message: u64) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM snail_caught WHERE message_id = ?1)")?
        .query_row([message], |row| row.get(0))
}

/// Snails caught since `since`, in every server.
pub fn caught_since(conn: &Connection, since: i64) -> rusqlite::Result<u64> {
    conn.prepare_cached("SELECT count(*) FROM snail_caught WHERE caught_at >= ?1")?
        .query_row([since], |row| row.get(0))
}

/// The server's top snailers since `since` (0 for all time): (author, snails), most first,
/// at most `limit`.
pub fn top_snailers(
    conn: &Connection,
    guild: u64,
    since: i64,
    limit: usize,
) -> rusqlite::Result<Vec<(u64, u64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT author_id, count(*) AS snails FROM snail_caught
         WHERE guild_id = ?1 AND caught_at >= ?2
         GROUP BY author_id ORDER BY snails DESC, author_id LIMIT ?3",
    )?;
    stmt.query_map(params![guild, since, limit as i64], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?
    .collect()
}

/// One author's leaderboard stats since `since` in `guild`: `Some((rank, snails, total_authors))`
/// computed in SQL via `COUNT(*) + 1`, or `None` when the author has 0 snails.
pub fn author_snail_stats(
    conn: &Connection,
    guild: u64,
    author: u64,
    since: i64,
) -> rusqlite::Result<Option<(usize, u64, usize)>> {
    let snails: u64 = conn
        .prepare_cached(
            "SELECT count(*) FROM snail_caught
             WHERE guild_id = ?1 AND author_id = ?2 AND caught_at >= ?3",
        )?
        .query_row(params![guild, author, since], |row| row.get(0))?;
    if snails == 0 {
        return Ok(None);
    }
    let (rank, total): (usize, usize) = conn
        .prepare_cached(
            "WITH counts AS (
                 SELECT author_id, count(*) AS snails
                 FROM snail_caught
                 WHERE guild_id = ?1 AND caught_at >= ?3
                 GROUP BY author_id
             )
             SELECT
                 1 + (SELECT count(*) FROM counts WHERE snails > ?4 OR (snails = ?4 AND author_id < ?2)),
                 (SELECT count(*) FROM counts)",
        )?
        .query_row(params![guild, author, since, snails], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    Ok(Some((rank, snails, total)))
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

        // EXPLAIN QUERY PLAN must use snail_pictures_guild_aspect and snail_picture_crops_guild_aspect
        // without SCAN or TEMP B-TREE.
        for (sql, expected_idx) in [
            (
                "EXPLAIN QUERY PLAN
                 SELECT message_id, position, aspect, hash0
                 FROM snail_pictures
                 WHERE guild_id = ?1
                   AND (aspect, message_id, position) > (?2, ?3, ?4)
                   AND aspect <= ?5
                   AND message_id < ?6
                 ORDER BY aspect, message_id, position
                 LIMIT ?7",
                "snail_pictures_guild_aspect",
            ),
            (
                "EXPLAIN QUERY PLAN
                 SELECT message_id, position, aspect, crops
                 FROM snail_picture_crops
                 WHERE guild_id = ?1
                   AND (aspect, message_id, position) > (?2, ?3, ?4)
                   AND aspect <= ?5
                   AND message_id < ?6
                 ORDER BY aspect, message_id, position
                 LIMIT ?7",
                "snail_picture_crops_guild_aspect",
            ),
        ] {
            let mut stmt = conn.prepare(sql).unwrap();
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
                joined.contains(expected_idx),
                "expected {expected_idx} in query plan: {joined}"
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
    }

    #[test]
    fn two_pass_hash0_and_crops_match_legacy_close_to_bit_for_bit() {
        let mut conn = test_connection("snails", MIGRATIONS);
        let mk_fp = |aspect: f32, seed: u8, crop_override: Option<(usize, u8)>| {
            let mut hashes = Vec::with_capacity(HASHES * HASH_BYTES);
            for idx in 0..HASHES {
                let val = if crop_override.is_some_and(|(ci, _)| ci == idx) {
                    crop_override.unwrap().1
                } else {
                    seed.wrapping_add(idx as u8)
                };
                hashes.extend_from_slice(&[val; HASH_BYTES]);
            }
            Fingerprint { aspect, hashes }
        };

        // Message 10: hash0 matches checked[0] exactly (distance 0).
        // Message 11: hash0 differs completely (all bits flipped), but crop 5 matches checked[0].hash0!
        // Message 12: hash0 is slightly noisy (2 bytes = 16 bits), crop 10 is exact (distance 0) -> Pass 2 tightens!
        // Message 13: completely unrelated.
        save_now(
            &mut conn,
            &indexed(10, &[], vec![mk_fp(1.0, 0x10, None)]),
            0,
        );
        save_now(
            &mut conn,
            &indexed(11, &[], vec![mk_fp(1.0, 0xFF, Some((5, 0x42)))]),
            0,
        );
        let mut msg12_fp = mk_fp(1.0, 0x42, Some((10, 0x42)));
        msg12_fp.hashes[0] ^= 0xFF;
        msg12_fp.hashes[1] ^= 0xFF; // 16 bits difference on hash0
        save_now(&mut conn, &indexed(12, &[], vec![msg12_fp]), 0);
        save_now(
            &mut conn,
            &indexed(13, &[], vec![mk_fp(1.0, 0xAA, None)]),
            0,
        );

        let checked = vec![mk_fp(1.0, 0x42, Some((3, 0x10)))];
        let (min_a, max_a) = aspect_bounds(1.0);
        let (legacy_rows, _) = pictures_after(&conn, 1, 999, max_a, (min_a as f64, 0, -1)).unwrap();
        let mut expected = close_to(&checked, &legacy_rows);
        expected.sort_by_key(|c| (c.distance, c.message, c.position, c.checked));

        let (h0_rows, _) = hash0_after(&conn, 1, 999, max_a, (min_a as f64, 0, -1)).unwrap();
        let p1 = close_to_hash0(&checked, &h0_rows);
        let mut best_map: HashMap<(u64, usize, usize), u32> = HashMap::new();
        for m in p1 {
            best_map
                .entry((m.message, m.position, m.checked))
                .and_modify(|d| *d = (*d).min(m.distance))
                .or_insert(m.distance);
        }
        let (crop_rows, _) = crops_after(&conn, 1, 999, max_a, (min_a as f64, 0, -1)).unwrap();
        for m in close_to_crops(&checked, &crop_rows, &best_map) {
            best_map
                .entry((m.message, m.position, m.checked))
                .and_modify(|d| *d = (*d).min(m.distance))
                .or_insert(m.distance);
        }
        let mut actual: Vec<CandidateMatch> = best_map
            .into_iter()
            .map(|((message, position, checked), distance)| CandidateMatch {
                message,
                position,
                checked,
                distance,
            })
            .collect();
        actual.sort_by_key(|c| (c.distance, c.message, c.position, c.checked));

        let norm = |v: &[CandidateMatch]| {
            v.iter()
                .map(|c| (c.message, c.position, c.checked, c.distance))
                .collect::<Vec<_>>()
        };
        assert_eq!(norm(&actual), norm(&expected));
        // Specifically verify msg 10 (via checked[0].crop 3 == 0x10), msg 11 (via stored crop 5 == 0x42),
        // and msg 12 (tightened from 16 -> 0 via Pass 2).
        assert_eq!(
            norm(&actual),
            vec![(10, 0, 0, 0), (11, 0, 0, 0), (12, 0, 0, 0)]
        );
    }

    #[test]
    fn author_snail_stats_and_author_recent_filter_match_top_snailers() {
        let conn = test_connection("snails", MIGRATIONS);
        for (msg, author, at) in [
            (1, 10, 1000),
            (2, 10, 2000),
            (3, 10, 3000),
            (4, 20, 2000),
            (5, 20, 3000),
            (6, 30, 2000),
            (7, 30, 3000),
        ] {
            record_caught(&conn, &catch(1, msg, author, at)).unwrap();
        }
        // Author 20 and 30 tie at 2 snails; lower author_id (20) ranks #2, 30 ranks #3.
        assert_eq!(
            author_snail_stats(&conn, 1, 10, 0).unwrap(),
            Some((1, 3, 3))
        );
        assert_eq!(
            author_snail_stats(&conn, 1, 20, 0).unwrap(),
            Some((2, 2, 3))
        );
        assert_eq!(
            author_snail_stats(&conn, 1, 30, 0).unwrap(),
            Some((3, 2, 3))
        );
        assert_eq!(author_snail_stats(&conn, 1, 99, 0).unwrap(), None);

        let filtered = recent_caught_matching_author(&conn, 1, Some(20), 10, |_| true).unwrap();
        assert_eq!(
            filtered.iter().map(|c| c.message).collect::<Vec<_>>(),
            vec![5, 4]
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

    #[test]
    fn reply_cleanup_cursor_advances_removes_updates_and_finishes() {
        let mut conn = test_connection("snails", MIGRATIONS);
        assert_eq!(reply_cleanup_cursor(&conn).unwrap(), Some(0));

        // 10: indexed with link, caught (channel from snail_messages fallback)
        save_now(&mut conn, &indexed(10, &["x:1"], vec![]), 0);
        conn.execute(
            "INSERT INTO snail_caught (message_id, guild_id, author_id, caught_at)
             VALUES (10, 1, 110, 1000)",
            [],
        )
        .unwrap();
        // 11: indexed with link, caught with explicit channel & original
        save_now(&mut conn, &indexed(11, &["x:1"], vec![]), 0);
        record_caught(&conn, &catch(1, 11, 111, 2000)).unwrap();
        // 12: indexed with picture only, caught
        save_now(&mut conn, &indexed(12, &[], vec![fp(1)]), 0);
        record_caught(&conn, &catch(1, 12, 112, 3000)).unwrap();
        // 13: deleted from snail_messages/snail_links/snail_pictures -> skipped by query
        record_caught(&conn, &catch(1, 13, 113, 4000)).unwrap();

        let batch = caught_for_reply_cleanup(&conn, 0, 10).unwrap();
        assert_eq!(
            batch,
            [
                CaughtCandidate {
                    message: 10,
                    guild: 1,
                    channel: 10,
                    original: None,
                },
                CaughtCandidate {
                    message: 11,
                    guild: 1,
                    channel: 20,
                    original: Some(1),
                },
                CaughtCandidate {
                    message: 12,
                    guild: 1,
                    channel: 20,
                    original: Some(1),
                },
            ]
        );

        advance_reply_cleanup(&mut conn, 10, ReplyCleanupAction::Keep).unwrap();
        assert_eq!(reply_cleanup_cursor(&conn).unwrap(), Some(10));
        assert!(is_caught(&conn, 10).unwrap());

        advance_reply_cleanup(&mut conn, 11, ReplyCleanupAction::Remove).unwrap();
        assert_eq!(reply_cleanup_cursor(&conn).unwrap(), Some(11));
        assert!(!is_caught(&conn, 11).unwrap());

        advance_reply_cleanup(
            &mut conn,
            12,
            ReplyCleanupAction::UpdateOriginal(Posted {
                message: 99,
                channel: 77,
                author: 500,
            }),
        )
        .unwrap();
        assert_eq!(reply_cleanup_cursor(&conn).unwrap(), Some(12));
        let recent = recent_caught(&conn, 1, 10).unwrap();
        let row12 = recent.iter().find(|r| r.message == 12).unwrap();
        assert_eq!(row12.original, Some((77, 99)));

        assert!(caught_for_reply_cleanup(&conn, 12, 10).unwrap().is_empty());
        finish_reply_cleanup(&conn).unwrap();
        assert_eq!(reply_cleanup_cursor(&conn).unwrap(), None);
    }
}
