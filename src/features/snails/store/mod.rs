//! The tables and queries. Synchronous; run them with `ctx.db.call`.
//!
//! This file has the tables and saving what a message holds. The rest is split by what it's
//! for, and reached as `store::name` like everything here:
//! - `matches.rs`: older messages with the same links or pictures, and the snails counted
//! - `failures.rs`: pictures that failed to download, waiting for another try
//! - `crawl.rs`: the backlog crawl through a server's channels

mod crawl;
mod failures;
mod matches;

pub use self::crawl::*;
pub use self::failures::*;
pub use self::matches::*;

use std::collections::HashSet;

use rusqlite::{Connection, Transaction, params, params_from_iter};

use super::fingerprint::{CROPS_BYTES, Fingerprint, HASH_BYTES, HASHES};

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE snail_messages (
        message_id INTEGER PRIMARY KEY,
        guild_id INTEGER NOT NULL,
        channel_id INTEGER NOT NULL,
        author_id INTEGER NOT NULL
    );
    -- Link keys (see links.rs) in each message.
    CREATE TABLE snail_links (
        guild_id INTEGER NOT NULL,
        key TEXT NOT NULL,
        message_id INTEGER NOT NULL REFERENCES snail_messages (message_id) ON DELETE CASCADE,
        PRIMARY KEY (guild_id, key, message_id)
    );
    -- Fingerprints (see fingerprint.rs) of the pictures in each message. `position` is the
    -- picture's place in `collect::pictures`, to find it again.
    CREATE TABLE snail_pictures (
        message_id INTEGER NOT NULL REFERENCES snail_messages (message_id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        guild_id INTEGER NOT NULL,
        aspect REAL NOT NULL,
        hashes BLOB NOT NULL,
        PRIMARY KEY (message_id, position)
    );
    CREATE INDEX snail_pictures_guild ON snail_pictures (guild_id);
    -- The backlog crawl: one row per channel or thread, read from newest to oldest.
    CREATE TABLE snail_crawl (
        channel_id INTEGER PRIMARY KEY,
        guild_id INTEGER NOT NULL,
        name TEXT NOT NULL,
        before_id INTEGER,
        finished INTEGER NOT NULL DEFAULT 0,
        messages INTEGER NOT NULL DEFAULT 0,
        pictures INTEGER NOT NULL DEFAULT 0,
        error TEXT
    );
    -- Servers whose crawl an admin started and hasn't paused.
    CREATE TABLE snail_backfills (
        guild_id INTEGER PRIMARY KEY,
        running INTEGER NOT NULL
    );",
    // 2: new messages that turned out to be snails, for the control panel's count.
    "CREATE TABLE snail_caught (
        message_id INTEGER PRIMARY KEY,
        guild_id INTEGER NOT NULL,
        author_id INTEGER NOT NULL,
        caught_at INTEGER NOT NULL        -- unix seconds
    );",
    // 3: edits, deletes, failed downloads and the startup catch-up.
    "-- Where each picture came from (host and path of the original, without Discord's signed
    -- query), so an edit keeps the fingerprints of pictures that didn't change.
    ALTER TABLE snail_pictures ADD COLUMN source TEXT;
    -- Edits and deletes remove a message's links by message.
    CREATE INDEX snail_links_message ON snail_links (message_id);
    -- The startup catch-up looks for the newest saved message per channel.
    CREATE INDEX snail_messages_channel ON snail_messages (channel_id, message_id);
    -- Pictures that failed to download, retried later. Not tied to snail_messages: a message
    -- whose only picture failed has no row there.
    CREATE TABLE snail_failures (
        message_id INTEGER NOT NULL,
        source TEXT NOT NULL,             -- like snail_pictures.source
        position INTEGER NOT NULL,
        guild_id INTEGER NOT NULL,
        channel_id INTEGER NOT NULL,
        author_id INTEGER NOT NULL,
        host TEXT NOT NULL,               -- who served it, to spot a provider with trouble
        error TEXT NOT NULL,
        first_failed INTEGER NOT NULL,    -- unix seconds
        last_tried INTEGER NOT NULL,
        next_try INTEGER NOT NULL,
        attempts INTEGER NOT NULL,
        PRIMARY KEY (message_id, source)
    );
    CREATE INDEX snail_failures_due ON snail_failures (next_try);
    -- The newest message the backfill or the catch-up read in each channel.
    ALTER TABLE snail_crawl ADD COLUMN newest_id INTEGER;",
    // 4: pictures dropped after their last try.
    "-- Pictures dropped after their last failed try, counted per host for
    -- `/snails backfill status`.
    CREATE TABLE snail_dropped (
        guild_id INTEGER NOT NULL,
        host TEXT NOT NULL,
        count INTEGER NOT NULL,
        PRIMARY KEY (guild_id, host)
    );",
    // 5: `/snails top`, the leaderboard, counts a server's snails since a time.
    "CREATE INDEX snail_caught_guild ON snail_caught (guild_id, caught_at);",
    // 6: `/snails recent` links each snail and the earlier post it repeated. Snails counted
    // before this have NULL here.
    "ALTER TABLE snail_caught ADD COLUMN channel_id INTEGER;
    ALTER TABLE snail_caught ADD COLUMN original_id INTEGER;
    ALTER TABLE snail_caught ADD COLUMN original_channel_id INTEGER;",
    // 7: before #156 every site's links were saved, daily games like rngdle.com too. This
    // asks the next start to drop the ones that no longer count, once (see `drop_old_links`).
    "CREATE TABLE snail_link_cleanup (pending INTEGER NOT NULL);
    INSERT INTO snail_link_cleanup VALUES (1);",
    // 8: `caught_since` (the status picture's "Caught this week") filters by caught_at across
    // every server, without a guild_id.
    "CREATE INDEX IF NOT EXISTS idx_snail_caught_at ON snail_caught (caught_at);",
    // 9: aspect-filtered picture scan, guild crawl lookups, and guild failure summaries.
    "CREATE INDEX IF NOT EXISTS snail_pictures_guild_aspect ON snail_pictures (guild_id, aspect, message_id, position);
    CREATE INDEX IF NOT EXISTS snail_crawl_guild ON snail_crawl (guild_id);
    CREATE INDEX IF NOT EXISTS snail_failures_guild ON snail_failures (guild_id);",
    // 10: split 2,592-byte `hashes` into 32-byte `hash0` + zstd-compressed `snail_picture_crops`.
    "DROP INDEX IF EXISTS snail_pictures_guild;
    CREATE TABLE snail_picture_crops (
        message_id INTEGER NOT NULL REFERENCES snail_messages (message_id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        guild_id INTEGER NOT NULL,
        aspect REAL NOT NULL,
        crops BLOB NOT NULL,
        PRIMARY KEY (message_id, position)
    );
    CREATE INDEX snail_picture_crops_guild_aspect
        ON snail_picture_crops (guild_id, aspect, message_id, position);
    ALTER TABLE snail_pictures ADD COLUMN hash0 BLOB;",
    // 11: one-time resumable cleanup of old `snail_caught` rows from replies that repeated
    // a link already in the message they replied to (such as a link-fixing bot).
    "CREATE TABLE snail_reply_cleanup (after_message_id INTEGER NOT NULL);
    INSERT INTO snail_reply_cleanup VALUES (0);",
];

/// Format version byte for `snail_picture_crops.crops` (`0x01 || zstd(crops, level 3)`).
pub const CROPS_VERSION: u8 = 0x01;

pub(super) fn encode_crops(raw_crops: &[u8]) -> rusqlite::Result<Vec<u8>> {
    let compressed = zstd::bulk::compress(raw_crops, 3)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    let mut out = Vec::with_capacity(1 + compressed.len());
    out.push(CROPS_VERSION);
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub(super) fn decode_crops_into(blob: &[u8], out: &mut [u8]) -> bool {
    if blob.first().copied() != Some(CROPS_VERSION) || out.len() != CROPS_BYTES {
        return false;
    }
    matches!(
        zstd::bulk::decompress_to_buffer(&blob[1..], out),
        Ok(n) if n == CROPS_BYTES
    )
}

/// Re-entrant, crash-safe backfill & table rebuild for Snails Migration 10: splits legacy
/// `snail_pictures.hashes` (2,592 bytes) into `hash0` (32 bytes) and `zstd`-compressed
/// `snail_picture_crops` in 2,000-row batches, then rebuilds `snail_pictures` without
/// `hashes`. No-op once `hashes` is gone.
pub fn migrate_picture_crops(conn: &mut Connection) -> anyhow::Result<usize> {
    let has_hashes: bool = {
        let mut stmt = conn.prepare("PRAGMA table_info(snail_pictures)")?;
        let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut found = false;
        for col in cols {
            if col? == "hashes" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_hashes {
        return Ok(0);
    }

    let mut migrated = 0usize;
    loop {
        let tx = conn.transaction()?;
        let batch: Vec<(u64, i64, u64, f64, Vec<u8>)> = {
            let mut select = tx.prepare_cached(
                "SELECT message_id, position, guild_id, aspect, hashes
                 FROM snail_pictures
                 WHERE hash0 IS NULL
                 LIMIT 2000",
            )?;
            select
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?
        };
        if batch.is_empty() {
            drop(tx);
            break;
        }
        {
            let mut insert_crop = tx.prepare_cached(
                "INSERT OR IGNORE INTO snail_picture_crops
                     (message_id, position, guild_id, aspect, crops)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut update_hash0 = tx.prepare_cached(
                "UPDATE snail_pictures SET hash0 = ?1 WHERE message_id = ?2 AND position = ?3",
            )?;
            for (message_id, position, guild_id, aspect, hashes) in &batch {
                if hashes.len() == HASHES * HASH_BYTES {
                    let hash0 = &hashes[..HASH_BYTES];
                    let crops = encode_crops(&hashes[HASH_BYTES..])?;
                    insert_crop.execute(params![message_id, position, guild_id, aspect, crops])?;
                    update_hash0.execute(params![hash0, message_id, position])?;
                } else {
                    // Malformed legacy row: advance cursor cleanly without slice-panicking.
                    update_hash0.execute(params![&[] as &[u8], message_id, position])?;
                }
            }
        }
        tx.commit()?;
        migrated += batch.len();
    }

    let remaining: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM snail_pictures WHERE hash0 IS NULL)",
        [],
        |row| row.get(0),
    )?;
    if !remaining {
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE snail_pictures_new (
                message_id INTEGER NOT NULL REFERENCES snail_messages (message_id) ON DELETE CASCADE,
                position INTEGER NOT NULL,
                guild_id INTEGER NOT NULL,
                aspect REAL NOT NULL,
                hash0 BLOB NOT NULL,
                source TEXT,
                PRIMARY KEY (message_id, position)
            );
            INSERT INTO snail_pictures_new (message_id, position, guild_id, aspect, hash0, source)
            SELECT message_id, position, guild_id, aspect, coalesce(hash0, X''), source
            FROM snail_pictures;
            DROP TABLE snail_pictures;
            ALTER TABLE snail_pictures_new RENAME TO snail_pictures;
            CREATE INDEX snail_pictures_guild_aspect
                ON snail_pictures (guild_id, aspect, message_id, position);",
        )?;
        tx.commit()?;
    }

    Ok(migrated)
}

/// A fingerprinted picture of a message.
#[derive(Debug, Clone)]
pub struct StoredPicture {
    /// Its place in `collect::pictures`.
    pub position: usize,
    /// Host and path of the original (see `collect::Picture::source`).
    pub source: String,
    pub fp: Fingerprint,
}

/// A picture that couldn't be downloaded.
#[derive(Debug, Clone)]
pub struct Failure {
    pub position: usize,
    pub source: String,
    pub host: String,
    pub error: String,
}

/// What was found in one message.
pub struct Indexed {
    pub guild: u64,
    pub channel: u64,
    pub message: u64,
    pub author: u64,
    pub links: Vec<String>,
    pub pictures: Vec<StoredPicture>,
    /// Pictures that failed to download, to try again later.
    pub failed: Vec<Failure>,
    /// Sources of pictures that failed before and weren't tried this time: left to the
    /// retry loop, their rows stay as they are.
    pub waiting: Vec<String>,
}

/// Whether a message was read before: it has saved links or pictures, or a picture waiting
/// to be retried.
pub fn is_indexed(conn: &Connection, message: u64) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM snail_messages WHERE message_id = ?1)
             OR EXISTS (SELECT 1 FROM snail_failures WHERE message_id = ?1)",
    )?
    .query_row([message], |row| row.get(0))
}

/// Returns the subset of `messages` that already have rows in `snail_messages` or `snail_failures`.
pub fn existing_messages(conn: &Connection, messages: &[u64]) -> rusqlite::Result<HashSet<u64>> {
    const CHUNK_SIZE: usize = 500;
    let mut found = HashSet::new();
    if messages.is_empty() {
        return Ok(found);
    }
    let mut unique = messages.to_vec();
    unique.sort_unstable();
    unique.dedup();
    for chunk in unique.chunks(CHUNK_SIZE) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT message_id FROM snail_messages WHERE message_id IN ({placeholders})
             UNION
             SELECT message_id FROM snail_failures WHERE message_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |row| row.get::<_, u64>(0))?;
        for row in rows {
            found.insert(row?);
        }
    }
    Ok(found)
}

/// Saves what a message holds now. It replaces what was saved for it before, so links and
/// pictures an edit removed stop counting. A message with no links or pictures left has no
/// row at all. Failed pictures keep their attempt count across saves; ones that are no
/// longer failing (or no longer in the message) are dropped from the retry list.
pub fn save(tx: &Transaction, found: &Indexed, now: i64) -> rusqlite::Result<()> {
    let id = found.message;
    tx.prepare_cached("DELETE FROM snail_links WHERE message_id = ?1")?
        .execute([id])?;
    tx.prepare_cached("DELETE FROM snail_picture_crops WHERE message_id = ?1")?
        .execute([id])?;
    tx.prepare_cached("DELETE FROM snail_pictures WHERE message_id = ?1")?
        .execute([id])?;
    if found.links.is_empty() && found.pictures.is_empty() {
        tx.prepare_cached("DELETE FROM snail_messages WHERE message_id = ?1")?
            .execute([id])?;
    } else {
        tx.prepare_cached(
            "INSERT OR IGNORE INTO snail_messages (message_id, guild_id, channel_id, author_id)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![id, found.guild, found.channel, found.author])?;
    }
    {
        let mut insert_link = tx.prepare_cached(
            "INSERT OR IGNORE INTO snail_links (guild_id, key, message_id) VALUES (?1, ?2, ?3)",
        )?;
        for key in &found.links {
            insert_link.execute(params![found.guild, key, id])?;
        }
    }
    for picture in &found.pictures {
        insert_picture(tx, id, found.guild, picture)?;
    }

    // Earlier failures of this message: (source, first failed, attempts).
    let earlier: Vec<(String, i64, u32)> = tx
        .prepare_cached(
            "SELECT source, first_failed, attempts FROM snail_failures WHERE message_id = ?1",
        )?
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // Rows of pictures no longer failing (or no longer in the message) go. Waiting ones stay
    // untouched; failed ones are written again below.
    for (source, _, _) in &earlier {
        if !found.waiting.contains(source) {
            drop_failure(tx, id, source)?;
        }
    }
    let mut insert_failure = tx.prepare_cached(
        "INSERT OR REPLACE INTO snail_failures (message_id, source, position, guild_id,
             channel_id, author_id, host, error, first_failed, last_tried, next_try, attempts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    for failure in &found.failed {
        let (first, attempts) = earlier
            .iter()
            .find(|(source, _, _)| *source == failure.source)
            .map(|(_, first, attempts)| (*first, attempts + 1))
            .unwrap_or((now, 1));
        insert_failure.execute(params![
            id,
            failure.source,
            failure.position as i64,
            found.guild,
            found.channel,
            found.author,
            failure.host,
            failure.error,
            first,
            now,
            now + retry_delay(attempts),
            attempts
        ])?;
    }
    Ok(())
}

pub(super) fn insert_picture(
    conn: &Connection,
    message: u64,
    guild: u64,
    picture: &StoredPicture,
) -> rusqlite::Result<()> {
    let hashes = &picture.fp.hashes;
    let hash0 = if hashes.len() >= HASH_BYTES {
        &hashes[..HASH_BYTES]
    } else {
        &[]
    };
    conn.prepare_cached(
        "INSERT OR REPLACE INTO snail_pictures (message_id, position, guild_id, aspect, hash0, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        message,
        picture.position as i64,
        guild,
        picture.fp.aspect,
        hash0,
        picture.source
    ])?;
    if hashes.len() == HASHES * HASH_BYTES {
        let crops = encode_crops(&hashes[HASH_BYTES..])?;
        conn.prepare_cached(
            "INSERT OR REPLACE INTO snail_picture_crops
                 (message_id, position, guild_id, aspect, crops)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            message,
            picture.position as i64,
            guild,
            picture.fp.aspect,
            crops
        ])?;
    }
    Ok(())
}

/// The link keys saved for a message.
pub fn message_links(conn: &Connection, message: u64) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached("SELECT key FROM snail_links WHERE message_id = ?1")?
        .query_map([message], |row| row.get(0))?
        .collect()
}

/// A picture saved for a message. `source` is None for pictures saved before it was kept.
pub struct SavedPicture {
    pub position: usize,
    pub source: Option<String>,
    pub fp: Fingerprint,
}

pub fn message_pictures(conn: &Connection, message: u64) -> rusqlite::Result<Vec<SavedPicture>> {
    let mut stmt = conn.prepare_cached(
        "SELECT p.position, p.source, p.aspect, p.hash0, c.crops
         FROM snail_pictures p
         LEFT JOIN snail_picture_crops c
             ON c.message_id = p.message_id AND c.position = p.position
         WHERE p.message_id = ?1",
    )?;
    let mut rows = stmt.query([message])?;
    let mut out = Vec::new();
    let mut crops_buf = vec![0u8; CROPS_BYTES];
    while let Some(row) = rows.next()? {
        let position: i64 = row.get(0)?;
        let source: Option<String> = row.get(1)?;
        let aspect: f32 = row.get(2)?;
        let hash0: Vec<u8> = row.get(3)?;
        let crops_blob: Option<Vec<u8>> = row.get(4)?;
        let Some(crops_blob) = crops_blob else {
            continue;
        };
        if hash0.len() != HASH_BYTES || !decode_crops_into(&crops_blob, &mut crops_buf) {
            continue;
        }
        let mut hashes = Vec::with_capacity(HASHES * HASH_BYTES);
        hashes.extend_from_slice(&hash0);
        hashes.extend_from_slice(&crops_buf);
        out.push(SavedPicture {
            position: position as usize,
            source,
            fp: Fingerprint { aspect, hashes },
        });
    }
    Ok(out)
}

/// Forgets a message that no longer exists: its links, pictures and failed pictures. A
/// snail it was counted as stays counted (it was posted, even if it's gone now).
pub fn forget(conn: &Connection, message: u64) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM snail_messages WHERE message_id = ?1")?
        .execute([message])?;
    conn.prepare_cached("DELETE FROM snail_failures WHERE message_id = ?1")?
        .execute([message])?;
    Ok(())
}

/// Forgets several deleted messages in one SQLite transaction.
pub fn forget_all(conn: &mut Connection, messages: &[u64]) -> rusqlite::Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for &message in messages {
        forget(&tx, message)?;
    }
    tx.commit()
}

/// Once after migration 7: drops saved links for which `counts` is false, and returns how
/// many went. Does nothing on later starts, so articles saved since stay.
pub fn drop_old_links(conn: &mut Connection, counts: fn(&str) -> bool) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let pending: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM snail_link_cleanup)",
        [],
        |row| row.get(0),
    )?;
    if !pending {
        return Ok(0);
    }
    let keys: Vec<(i64, String)> = tx
        .prepare_cached("SELECT DISTINCT guild_id, key FROM snail_links")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut dropped = 0;
    {
        let mut del_link =
            tx.prepare_cached("DELETE FROM snail_links WHERE guild_id = ?1 AND key = ?2")?;
        for (guild, key) in keys {
            if !counts(&key) {
                dropped += del_link.execute(params![guild, key])?;
            }
        }
    }
    tx.execute("DELETE FROM snail_link_cleanup", [])?;
    tx.commit()?;
    Ok(dropped)
}

/// Totals for the control panel: (links, pictures, crawl channels finished, crawl channels).
pub fn stats(conn: &Connection) -> rusqlite::Result<(u64, u64, u64, u64)> {
    conn.prepare_cached(
        "SELECT (SELECT count(*) FROM snail_links), (SELECT count(*) FROM snail_pictures),
                (SELECT coalesce(sum(finished), 0) FROM snail_crawl),
                (SELECT count(*) FROM snail_crawl)",
    )?
    .query_row([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::core::db::test_connection;

    #[test]
    fn edits_replace_what_was_saved() {
        let mut conn = test_connection("snails", MIGRATIONS);
        save_now(&mut conn, &indexed(5, &["x:1", "x:2"], vec![fp(0)]), 0);
        assert_eq!(message_pictures(&conn, 5).unwrap().len(), 1);
        // The edit dropped x:1 and the picture and added x:3.
        save_now(&mut conn, &indexed(5, &["x:2", "x:3"], vec![]), 0);
        let mut links = message_links(&conn, 5).unwrap();
        links.sort();
        assert_eq!(links, ["x:2", "x:3"]);
        assert!(message_pictures(&conn, 5).unwrap().is_empty());
        let keys = vec!["x:1".to_string()];
        assert!(same_links(&conn, 1, &keys, 9).unwrap().is_empty());
        // Nothing left: the message is gone.
        save_now(&mut conn, &indexed(5, &[], vec![]), 0);
        assert!(!is_indexed(&conn, 5).unwrap());
    }

    #[test]
    fn old_links_are_dropped_once() {
        let mut conn = test_connection("snails", MIGRATIONS);
        save_now(&mut conn, &indexed(5, &["x:1", "rngdle.com/"], vec![]), 0);
        let counts = |key: &str| key.starts_with("x:");
        assert_eq!(drop_old_links(&mut conn, counts).unwrap(), 1);
        assert_eq!(message_links(&conn, 5).unwrap(), ["x:1"]);
        // An article saved later stays: the cleanup only runs once.
        save_now(
            &mut conn,
            &indexed(6, &["news.example.com/story"], vec![]),
            0,
        );
        assert_eq!(drop_old_links(&mut conn, counts).unwrap(), 0);
        assert_eq!(message_links(&conn, 6).unwrap(), ["news.example.com/story"]);
    }

    #[test]
    fn migration_8_creates_caught_at_index() {
        let conn = test_connection("snails", MIGRATIONS);
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'idx_snail_caught_at'
                       AND tbl_name = 'snail_caught'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(exists, "idx_snail_caught_at index should exist");
    }

    #[test]
    fn migration_9_creates_perf_indexes() {
        let conn = test_connection("snails", MIGRATIONS);
        for (index_name, table_name) in [
            ("snail_pictures_guild_aspect", "snail_pictures"),
            ("snail_crawl_guild", "snail_crawl"),
            ("snail_failures_guild", "snail_failures"),
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM sqlite_master
                         WHERE type = 'index' AND name = ?1 AND tbl_name = ?2
                     )",
                    params![index_name, table_name],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "{index_name} on {table_name} should exist");
        }
    }

    #[test]
    fn forget_all_removes_messages_in_one_transaction() {
        let mut conn = test_connection("snails", MIGRATIONS);
        let mut m5 = indexed(5, &["x:1"], vec![fp(0)]);
        m5.failed = vec![failure("cdn/5.png", "cdn")];
        save_now(&mut conn, &m5, 1_000);
        save_now(&mut conn, &indexed(6, &["x:2"], vec![fp(1)]), 1_000);
        save_now(&mut conn, &indexed(7, &["x:3"], vec![fp(2)]), 1_000);

        forget_all(&mut conn, &[]).unwrap();
        assert!(is_indexed(&conn, 5).unwrap());

        forget_all(&mut conn, &[5, 6]).unwrap();
        assert!(!is_indexed(&conn, 5).unwrap());
        assert!(!is_indexed(&conn, 6).unwrap());
        assert!(is_indexed(&conn, 7).unwrap());
        assert!(message_links(&conn, 5).unwrap().is_empty());
        assert!(message_pictures(&conn, 6).unwrap().is_empty());
        assert!(waiting_failures(&conn, 5).unwrap().is_empty());
    }

    #[test]
    fn migration_10_backfills_reentrantly_and_handles_malformed_rows() {
        use crate::core::db::{CORE_MIGRATIONS, configure, migrate};

        let mut conn = Connection::open_in_memory().unwrap();
        configure(&mut conn).unwrap();
        migrate(&mut conn, "core", CORE_MIGRATIONS).unwrap();
        migrate(&mut conn, "snails", &MIGRATIONS[..9]).unwrap();

        let valid_hashes: Vec<u8> = (0..(HASHES * HASH_BYTES))
            .map(|i| ((i * 17 + 3) % 251) as u8)
            .collect();
        conn.execute(
            "INSERT INTO snail_messages (message_id, guild_id, channel_id, author_id)
             VALUES (1, 10, 20, 100), (2, 10, 20, 101)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snail_pictures (message_id, position, guild_id, aspect, hashes, source)
             VALUES (1, 0, 10, 1.5, ?1, 'cdn/good.png'),
                    (2, 0, 10, 1.0, X'deadbeef', 'cdn/corrupt.png')",
            params![valid_hashes],
        )
        .unwrap();

        // Run Migration 10 SQL, simulate partial crash after inserting 1 crop row, then resume.
        migrate(&mut conn, "snails", MIGRATIONS).unwrap();
        conn.execute(
            "INSERT INTO snail_picture_crops (message_id, position, guild_id, aspect, crops)
             VALUES (1, 0, 10, 1.5, ?1)",
            params![encode_crops(&valid_hashes[HASH_BYTES..]).unwrap()],
        )
        .unwrap();

        assert_eq!(migrate_picture_crops(&mut conn).unwrap(), 2);
        // Second invocation must be an instant no-op because `hashes` column is gone.
        assert_eq!(migrate_picture_crops(&mut conn).unwrap(), 0);

        // `snail_pictures_guild` was dropped; `snail_pictures` rebuilt without `hashes`.
        let old_idx: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'snail_pictures_guild')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!old_idx);
        let has_hashes: bool = conn
            .prepare("PRAGMA table_info(snail_pictures)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .any(|c| c.unwrap() == "hashes");
        assert!(!has_hashes);

        // Valid row reconstructs exact 2,592-byte fingerprint; corrupt row is skipped safely.
        let pics1 = message_pictures(&conn, 1).unwrap();
        assert_eq!(pics1.len(), 1);
        assert_eq!(pics1[0].fp.hashes, valid_hashes);
        assert!((pics1[0].fp.aspect - 1.5).abs() < 1e-6);
        assert!(message_pictures(&conn, 2).unwrap().is_empty());

        // `existing_messages` returns messages in either `snail_messages` or `snail_failures`.
        conn.execute(
            "INSERT INTO snail_failures (message_id, source, position, guild_id, channel_id,
                 author_id, host, error, first_failed, last_tried, next_try, attempts)
             VALUES (99, 'cdn/fail.png', 0, 10, 20, 102, 'cdn', '403', 1, 1, 601, 1)",
            [],
        )
        .unwrap();
        let existing = existing_messages(&conn, &[1, 2, 99, 12345]).unwrap();
        assert_eq!(existing, HashSet::from([1, 2, 99]));
    }
}

/// Test helpers the tests of every store file share.
#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use crate::features::snails::fingerprint::{HASH_BYTES, HASHES};

    pub fn fp(byte: u8) -> Fingerprint {
        Fingerprint {
            aspect: 1.0,
            hashes: vec![byte; HASHES * HASH_BYTES],
        }
    }

    pub fn indexed(message: u64, links: &[&str], pictures: Vec<Fingerprint>) -> Indexed {
        Indexed {
            guild: 1,
            channel: 10,
            message,
            author: 100 + message,
            links: links.iter().map(|s| s.to_string()).collect(),
            pictures: pictures
                .into_iter()
                .enumerate()
                .map(|(position, fp)| StoredPicture {
                    position,
                    source: format!("cdn/{message}/{position}.png"),
                    fp,
                })
                .collect(),
            failed: Vec::new(),
            waiting: Vec::new(),
        }
    }

    /// A snail in channel 20 that repeated message 1 in channel 10.
    pub fn catch(guild: u64, message: u64, author: u64, at: i64) -> Catch {
        Catch {
            guild,
            message,
            channel: 20,
            author,
            at,
            original: Posted {
                message: 1,
                channel: 10,
                author: 101,
            },
        }
    }

    pub fn failure(source: &str, host: &str) -> Failure {
        Failure {
            position: 0,
            source: source.to_string(),
            host: host.to_string(),
            error: "403 Forbidden".to_string(),
        }
    }

    pub fn save_now(conn: &mut Connection, found: &Indexed, now: i64) {
        let tx = conn.transaction().unwrap();
        save(&tx, found, now).unwrap();
        tx.commit().unwrap();
    }
}
