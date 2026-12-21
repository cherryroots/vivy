//! The memory tables and every query on them. Plain synchronous `rusqlite`; the async code
//! runs these through `ctx.db.call(...)`, and the tests run them on an in-memory database.
//!
//! Each server has one memory folder, and each person has a private one for DMs. A folder
//! is named by its scope: `server:<guild id>` or `dm:<user id>`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

use super::folder::Folder;
use super::sweep;

const MAX_CLEAN_SCOPES: usize = 4096;

#[derive(Clone, Copy, Debug)]
struct ScopeDirtyState {
    dirty: bool,
    generation: u64,
}

static SCOPE_DIRTY_STATE: LazyLock<Mutex<HashMap<String, ScopeDirtyState>>> =
    LazyLock::new(Default::default);

fn evict_dirty_state_if_full(state: &mut HashMap<String, ScopeDirtyState>) {
    if state.len() >= MAX_CLEAN_SCOPES {
        state.retain(|_, v| v.dirty);
        if state.len() >= MAX_CLEAN_SCOPES {
            state.clear();
        }
    }
}

/// Marks `scope` as needing a semantic-index refresh on the next `recall_memory` lookup,
/// advancing its per-scope generation counter so concurrent indexers cannot mark stale
/// snapshots clean.
pub fn mark_scope_dirty(scope: &str) {
    let mut state = SCOPE_DIRTY_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = state.get_mut(scope) {
        entry.dirty = true;
        entry.generation = entry.generation.wrapping_add(1);
    } else {
        evict_dirty_state_if_full(&mut state);
        state.insert(
            scope.to_string(),
            ScopeDirtyState {
                dirty: true,
                generation: 1,
            },
        );
    }
}

/// Returns `(is_dirty, current_gen)` for `scope` without clearing the dirty flag.
pub fn scope_dirty_gen(scope: &str) -> (bool, u64) {
    let state = SCOPE_DIRTY_STATE.lock().unwrap_or_else(|e| e.into_inner());
    match state.get(scope) {
        Some(entry) => (entry.dirty, entry.generation),
        None => (true, 0),
    }
}

/// Marks `scope` clean only if its generation counter still equals `expected_gen`, preserving
/// dirty state when a concurrent mutation occurred while indexing was in flight.
pub fn mark_scope_clean_if_gen(scope: &str, expected_gen: u64) {
    let mut state = SCOPE_DIRTY_STATE.lock().unwrap_or_else(|e| e.into_inner());
    match state.get_mut(scope) {
        Some(entry) => {
            if entry.generation == expected_gen {
                entry.dirty = false;
            }
        }
        None if expected_gen == 0 => {
            evict_dirty_state_if_full(&mut state);
            state.insert(
                scope.to_string(),
                ScopeDirtyState {
                    dirty: false,
                    generation: 0,
                },
            );
        }
        None => {}
    }
}

/// Compatibility helper: returns `true` if `scope` is currently dirty and marks its
/// captured generation clean immediately. Prefer [`scope_dirty_gen`] +
/// [`mark_scope_clean_if_gen`] so concurrent readers wait until indexing completes.
pub fn take_scope_dirty(scope: &str) -> bool {
    let (dirty, generation) = scope_dirty_gen(scope);
    if dirty {
        mark_scope_clean_if_gen(scope, generation);
    }
    dirty
}

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE memory_files (
        scope TEXT NOT NULL,              -- server:<guild id> or dm:<user id>
        path TEXT NOT NULL,               -- /memories/...
        content TEXT NOT NULL,
        updated_at INTEGER NOT NULL,      -- unix seconds
        updated_by INTEGER NOT NULL,      -- the user who asked for the change
        PRIMARY KEY (scope, path)
    );
    -- Every change, so a wrong or mean note can be traced and undone by hand.
    CREATE TABLE memory_changes (
        id INTEGER PRIMARY KEY,
        scope TEXT NOT NULL,
        path TEXT NOT NULL,
        at INTEGER NOT NULL,
        user_id INTEGER NOT NULL,
        before TEXT,                      -- NULL for a new file
        after TEXT                        -- NULL for a deleted file
    );
    CREATE INDEX memory_changes_by_scope ON memory_changes (scope, at);",
    // 2: when Vivy last reflected on each server's folder.
    "CREATE TABLE memory_reflections (
        scope TEXT PRIMARY KEY,
        at INTEGER NOT NULL               -- unix seconds
    );",
    // 3: when Vivy last posted her diary in each diary channel.
    "CREATE TABLE memory_diaries (
        channel_id INTEGER PRIMARY KEY,
        at INTEGER NOT NULL               -- unix seconds
    );",
    // 4: the pictures on Vivy's profile in each server (her face and her banner), and when
    // her mood was last checked.
    "CREATE TABLE memory_pictures (
        guild_id INTEGER NOT NULL,
        slot TEXT NOT NULL,               -- avatar or banner
        name TEXT NOT NULL,               -- happy, night, ...
        fingerprint TEXT NOT NULL,        -- of the picture sent, to skip sending it again
        at INTEGER NOT NULL,              -- unix seconds
        PRIMARY KEY (guild_id, slot)
    );
    CREATE TABLE memory_mood_checks (
        scope TEXT PRIMARY KEY,
        at INTEGER NOT NULL               -- unix seconds
    );",
    // 5: where each folder's sweep (older notes reread by the reflection) stopped.
    "CREATE TABLE memory_sweeps (
        scope TEXT PRIMARY KEY,
        after TEXT NOT NULL               -- the last path swept; the next sweep starts after it
    );",
    // 6: full-text search index and chunk embeddings for hybrid memory recall.
    "CREATE VIRTUAL TABLE memory_fts USING fts5(
        scope UNINDEXED,
        path UNINDEXED,
        content,
        tokenize='porter unicode61'
    );
    INSERT INTO memory_fts (scope, path, content)
    SELECT scope, path, content FROM memory_files;
    CREATE TABLE memory_embeddings (
        scope TEXT NOT NULL,
        path TEXT NOT NULL,
        chunk_idx INTEGER NOT NULL,
        chunk_text TEXT NOT NULL,
        content_hash TEXT NOT NULL,
        model TEXT NOT NULL,
        dims INTEGER NOT NULL,
        vector BLOB NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (scope, path, chunk_idx)
    );
    CREATE INDEX memory_embeddings_by_scope ON memory_embeddings (scope);",
    // 7: indexes for time-based pruning & model-scoped embeddings, and external-content FTS5.
    "CREATE INDEX IF NOT EXISTS memory_changes_at ON memory_changes (at);
    DROP INDEX IF EXISTS memory_embeddings_by_scope;
    CREATE INDEX IF NOT EXISTS memory_embeddings_scope_model ON memory_embeddings (scope, model);
    DROP TABLE IF EXISTS memory_fts;
    CREATE VIRTUAL TABLE memory_fts USING fts5(
        scope UNINDEXED,
        path UNINDEXED,
        content,
        content='memory_files',
        content_rowid='rowid',
        tokenize='porter unicode61'
    );
    INSERT INTO memory_fts(memory_fts) VALUES('rebuild');",
    // 8: accelerate `newest_file` & `every_file` filtering by `path` and ordering by `updated_at DESC`.
    "CREATE INDEX IF NOT EXISTS memory_files_path_updated ON memory_files (path, updated_at DESC);",
];

/// The folder of a server, or of a person's DMs.
pub fn scope(guild: Option<u64>, user: u64) -> String {
    match guild {
        Some(guild) => format!("server:{guild}"),
        None => format!("dm:{user}"),
    }
}

/// Every file in a folder.
pub fn load(conn: &Connection, scope: &str) -> rusqlite::Result<Folder> {
    let mut stmt =
        conn.prepare_cached("SELECT path, content FROM memory_files WHERE scope = ?1")?;
    let rows = stmt.query_map([scope], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// Specific files in `scope` by path, avoiding loading the full scope when only a subset is
/// needed.
pub fn load_paths(conn: &Connection, scope: &str, paths: &[String]) -> rusqlite::Result<Folder> {
    const CHUNK_SIZE: usize = 500;
    let mut out = Folder::new();
    if paths.is_empty() {
        return Ok(out);
    }
    let mut unique: Vec<&str> = paths.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();
    for chunk in unique.chunks(CHUNK_SIZE) {
        let placeholders = (2..=chunk.len() + 1)
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT path, content FROM memory_files WHERE scope = ?1 AND path IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
        args.push(&scope);
        for p in chunk {
            args.push(p);
        }
        let rows = stmt.query_map(args.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (path, content) = row?;
            out.insert(path, content);
        }
    }
    Ok(out)
}

/// One file's content in `scope`, if it exists.
pub fn load_one(conn: &Connection, scope: &str, path: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT content FROM memory_files WHERE scope = ?1 AND path = ?2")?
        .query_row(params![scope, path], |row| row.get(0))
        .optional()
}

/// Number of files in `scope`.
pub fn count_files(conn: &Connection, scope: &str) -> rusqlite::Result<usize> {
    let count: i64 = conn
        .prepare_cached("SELECT count(*) FROM memory_files WHERE scope = ?1")?
        .query_row([scope], |row| row.get(0))?;
    Ok(count as usize)
}

/// Writes what changed between `before` and `after`, logs each change, and keeps
/// `memory_fts` and `memory_embeddings` synchronized.
pub fn save(
    conn: &Connection,
    scope: &str,
    before: &Folder,
    after: &Folder,
    user: u64,
    now: i64,
) -> rusqlite::Result<usize> {
    let changes = super::folder::changes(before, after);
    for (path, content) in &changes {
        let existing: Option<(i64, String)> = conn
            .query_row(
                "SELECT rowid, content FROM memory_files WHERE scope = ?1 AND path = ?2",
                params![scope, path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((rowid, old_content)) = existing {
            conn.execute(
                "INSERT INTO memory_fts(memory_fts, rowid, scope, path, content)
                 VALUES('delete', ?1, ?2, ?3, ?4)",
                params![rowid, scope, path, old_content],
            )?;
        }
        match content {
            Some(content) => {
                conn.execute(
                    "INSERT INTO memory_files (scope, path, content, updated_at, updated_by)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (scope, path) DO UPDATE SET
                        content = excluded.content,
                        updated_at = excluded.updated_at,
                        updated_by = excluded.updated_by",
                    params![scope, path, content, now, user],
                )?;
                let rowid: i64 = conn.query_row(
                    "SELECT rowid FROM memory_files WHERE scope = ?1 AND path = ?2",
                    params![scope, path],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "INSERT INTO memory_fts(rowid, scope, path, content) VALUES (?1, ?2, ?3, ?4)",
                    params![rowid, scope, path, content],
                )?;
                prune_stale_embeddings(conn, scope, path, content)?;
            }
            None => {
                conn.execute(
                    "DELETE FROM memory_files WHERE scope = ?1 AND path = ?2",
                    params![scope, path],
                )?;
                conn.execute(
                    "DELETE FROM memory_embeddings WHERE scope = ?1 AND path = ?2",
                    params![scope, path],
                )?;
            }
        }
        conn.prepare_cached(
            "INSERT INTO memory_changes (scope, path, at, user_id, before, after)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![scope, path, now, user, before.get(*path), content])?;
    }
    if !changes.is_empty() {
        mark_scope_dirty(scope);
    }
    Ok(changes.len())
}

/// Merges `memory_fts` b-tree segments to keep search latency and index footprint tight.
pub fn optimize_fts(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO memory_fts(memory_fts) VALUES('optimize')", [])?;
    Ok(())
}

/// Drops any cached `memory_embeddings` chunks for `(scope, path)` that no longer match the
/// precomputed `chunk_hashes` (shrunk chunk count or changed chunk hash), while keeping intact
/// chunks whose `(chunk_idx, content_hash)` are unchanged so re-indexing skips them.
pub fn prune_stale_embeddings_for_chunks(
    conn: &Connection,
    scope: &str,
    path: &str,
    chunk_hashes: &[&str],
) -> rusqlite::Result<()> {
    if chunk_hashes.is_empty() {
        conn.prepare_cached("DELETE FROM memory_embeddings WHERE scope = ?1 AND path = ?2")?
            .execute(params![scope, path])?;
        return Ok(());
    }
    conn.prepare_cached(
        "DELETE FROM memory_embeddings WHERE scope = ?1 AND path = ?2 AND chunk_idx >= ?3",
    )?
    .execute(params![scope, path, chunk_hashes.len() as i64])?;
    let mut stmt = conn.prepare_cached(
        "DELETE FROM memory_embeddings
         WHERE scope = ?1 AND path = ?2 AND chunk_idx = ?3 AND content_hash != ?4",
    )?;
    for (idx, hash) in chunk_hashes.iter().enumerate() {
        stmt.execute(params![scope, path, idx as i64, *hash])?;
    }
    Ok(())
}

/// Drops any cached `memory_embeddings` chunks for `(scope, path)` that no longer match the
/// updated file's chunks (shrunk chunk count or changed chunk hash), while keeping intact
/// chunks whose `(chunk_idx, content_hash)` are unchanged so re-indexing skips them.
fn prune_stale_embeddings(
    conn: &Connection,
    scope: &str,
    path: &str,
    content: &str,
) -> rusqlite::Result<()> {
    let chunks = super::recall::chunk_markdown(content);
    let hashes: Vec<&str> = chunks.iter().map(|c| c.hash.as_str()).collect();
    prune_stale_embeddings_for_chunks(conn, scope, path, &hashes)
}

/// One cached chunk embedding loaded from `memory_embeddings`.
#[derive(Debug, Clone)]
pub struct StoredEmbedding {
    pub path: String,
    pub chunk_idx: usize,
    pub chunk_text: String,
    pub vector: Vec<u8>,
}

/// Runs a scoped FTS5 BM25 search on `memory_fts`, returning `(path, content)` ordered best
/// match first.
pub fn search_fts(
    conn: &Connection,
    scope: &str,
    fts_query: &str,
    limit: usize,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, content FROM memory_fts
         WHERE memory_fts MATCH ?1 AND scope = ?2
         ORDER BY bm25(memory_fts)
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![fts_query, scope, limit as i64], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    rows.collect()
}

/// All cached embeddings in `scope` produced by `model`, joined against `memory_files`
/// so deleted or forgotten files can never leak out of `memory_embeddings`.
pub fn embeddings_in_scope(
    conn: &Connection,
    scope: &str,
    model: &str,
) -> rusqlite::Result<Vec<StoredEmbedding>> {
    let mut stmt = conn.prepare_cached(
        "SELECT e.path, e.chunk_idx, e.chunk_text, e.vector
         FROM memory_embeddings e
         INNER JOIN memory_files f
             ON f.scope = e.scope AND f.path = e.path
         WHERE e.scope = ?1 AND e.model = ?2",
    )?;
    let rows = stmt.query_map(params![scope, model], |row| {
        Ok(StoredEmbedding {
            path: row.get(0)?,
            chunk_idx: row.get::<_, i64>(1)? as usize,
            chunk_text: row.get(2)?,
            vector: row.get(3)?,
        })
    })?;
    rows.collect()
}

/// Cached `(path, chunk_idx, content_hash)` tuples for `scope` and `model`, used to decide
/// which chunks still need embedding.
pub fn embedding_hashes_in_scope(
    conn: &Connection,
    scope: &str,
    model: &str,
) -> rusqlite::Result<Vec<(String, usize, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, chunk_idx, content_hash FROM memory_embeddings
         WHERE scope = ?1 AND model = ?2",
    )?;
    let rows = stmt.query_map(params![scope, model], |row| {
        Ok((row.get(0)?, row.get::<_, i64>(1)? as usize, row.get(2)?))
    })?;
    rows.collect()
}

/// Every distinct scope that currently holds at least one file in `memory_files`.
pub fn all_scopes(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached("SELECT DISTINCT scope FROM memory_files ORDER BY scope")?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    rows.collect()
}

/// One chunk embedding ready to be written into `memory_embeddings`.
pub struct NewEmbedding<'a> {
    pub path: &'a str,
    pub chunk_idx: usize,
    pub chunk_text: &'a str,
    pub content_hash: &'a str,
    pub dims: usize,
    pub vector: &'a [u8],
}

/// Precomputed chunk hashes for a file, produced outside SQLite's write lock.
pub struct PrechunkedFile<'a> {
    pub path: &'a str,
    /// Snapshot of `memory_files.content` used when chunking, so concurrent edits can be
    /// detected inside the write transaction without re-running `chunk_markdown`.
    pub expected_content: &'a str,
    pub chunk_hashes: Vec<(usize, String)>,
}

/// Saves newly embedded chunks for `scope` using precomputed `chunk_hashes` (avoiding
/// `chunk_markdown` inside the SQLite write transaction) while still verifying that each
/// `(scope, path)` still exists and matches `expected_content`.
pub fn save_embeddings_prechunked(
    conn: &Connection,
    scope: &str,
    model: &str,
    prechunked: &[PrechunkedFile<'_>],
    rows: &[NewEmbedding<'_>],
    now: i64,
) -> rusqlite::Result<usize> {
    use std::collections::{HashMap, HashSet};

    let mut by_path: HashMap<&str, &PrechunkedFile<'_>> = HashMap::with_capacity(prechunked.len());
    let mut paths: HashSet<&str> = HashSet::with_capacity(prechunked.len() + rows.len());
    for pf in prechunked {
        by_path.insert(pf.path, pf);
        paths.insert(pf.path);
    }
    for row in rows {
        paths.insert(row.path);
    }

    let mut live_hashes: HashMap<(&str, usize), String> = HashMap::new();
    let mut select_stmt =
        conn.prepare_cached("SELECT content FROM memory_files WHERE scope = ?1 AND path = ?2")?;
    let mut del_file_stmt =
        conn.prepare_cached("DELETE FROM memory_embeddings WHERE scope = ?1 AND path = ?2")?;
    let mut del_stale_stmt = conn.prepare_cached(
        "DELETE FROM memory_embeddings
         WHERE scope = ?1 AND path = ?2 AND (chunk_idx >= ?3 OR model != ?4)",
    )?;
    for path in paths {
        let current: Option<String> = select_stmt
            .query_row(params![scope, path], |row| row.get(0))
            .optional()?;
        match current {
            None => {
                del_file_stmt.execute(params![scope, path])?;
            }
            Some(content) => {
                if let Some(pf) = by_path.get(path)
                    && pf.expected_content == content
                {
                    del_stale_stmt.execute(params![
                        scope,
                        path,
                        pf.chunk_hashes.len() as i64,
                        model
                    ])?;
                    for (idx, hash) in &pf.chunk_hashes {
                        live_hashes.insert((path, *idx), hash.clone());
                    }
                } else {
                    // Fallback only if file mutated concurrently while embedding was in flight.
                    let chunks = super::recall::chunk_markdown(&content);
                    del_stale_stmt.execute(params![scope, path, chunks.len() as i64, model])?;
                    for chunk in chunks {
                        live_hashes.insert((path, chunk.idx), chunk.hash);
                    }
                }
            }
        }
    }

    let mut stmt = conn.prepare_cached(
        "INSERT INTO memory_embeddings
            (scope, path, chunk_idx, chunk_text, content_hash, model, dims, vector, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (scope, path, chunk_idx) DO UPDATE SET
            chunk_text = excluded.chunk_text,
            content_hash = excluded.content_hash,
            model = excluded.model,
            dims = excluded.dims,
            vector = excluded.vector,
            updated_at = excluded.updated_at",
    )?;
    let mut saved = 0usize;
    for row in rows {
        let matches_live = live_hashes
            .get(&(row.path, row.chunk_idx))
            .is_some_and(|h| h == row.content_hash);
        if !matches_live {
            continue;
        }
        stmt.execute(params![
            scope,
            row.path,
            row.chunk_idx as i64,
            row.chunk_text,
            row.content_hash,
            model,
            row.dims as i64,
            row.vector,
            now
        ])?;
        saved += 1;
    }
    Ok(saved)
}

/// Saves newly embedded chunks for `scope` while verifying inside the caller's transaction
/// that each `(scope, path)` still exists in `memory_files` and that every chunk's hash still
/// matches the current file content. Skips any chunk whose file was deleted or modified while
/// embedding was in flight, and prunes stale/overshoot chunk rows. Returns how many chunks
/// were actually written.
pub fn save_embeddings(
    conn: &Connection,
    scope: &str,
    model: &str,
    file_chunk_counts: &[(&str, usize)],
    rows: &[NewEmbedding<'_>],
    now: i64,
) -> rusqlite::Result<usize> {
    use std::collections::{HashMap, HashSet};

    let mut paths: HashSet<&str> = file_chunk_counts.iter().map(|&(p, _)| p).collect();
    for row in rows {
        paths.insert(row.path);
    }

    // Re-read current content for every touched path so an in-flight delete or redaction edit
    // can never be resurrected by a slow embedding batch.
    let mut live_hashes: HashMap<(&str, usize), String> = HashMap::new();
    let mut select_stmt =
        conn.prepare_cached("SELECT content FROM memory_files WHERE scope = ?1 AND path = ?2")?;
    let mut del_file_stmt =
        conn.prepare_cached("DELETE FROM memory_embeddings WHERE scope = ?1 AND path = ?2")?;
    let mut del_stale_stmt = conn.prepare_cached(
        "DELETE FROM memory_embeddings
         WHERE scope = ?1 AND path = ?2 AND (chunk_idx >= ?3 OR model != ?4)",
    )?;
    for path in paths {
        let current: Option<String> = select_stmt
            .query_row(params![scope, path], |row| row.get(0))
            .optional()?;
        match current {
            None => {
                del_file_stmt.execute(params![scope, path])?;
            }
            Some(content) => {
                let chunks = super::recall::chunk_markdown(&content);
                del_stale_stmt.execute(params![scope, path, chunks.len() as i64, model])?;
                for chunk in chunks {
                    live_hashes.insert((path, chunk.idx), chunk.hash);
                }
            }
        }
    }

    let mut stmt = conn.prepare_cached(
        "INSERT INTO memory_embeddings
            (scope, path, chunk_idx, chunk_text, content_hash, model, dims, vector, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (scope, path, chunk_idx) DO UPDATE SET
            chunk_text = excluded.chunk_text,
            content_hash = excluded.content_hash,
            model = excluded.model,
            dims = excluded.dims,
            vector = excluded.vector,
            updated_at = excluded.updated_at",
    )?;
    let mut saved = 0usize;
    for row in rows {
        let matches_live = live_hashes
            .get(&(row.path, row.chunk_idx))
            .is_some_and(|h| h == row.content_hash);
        if !matches_live {
            continue;
        }
        stmt.execute(params![
            scope,
            row.path,
            row.chunk_idx as i64,
            row.chunk_text,
            row.content_hash,
            model,
            row.dims as i64,
            row.vector,
            now
        ])?;
        saved += 1;
    }
    Ok(saved)
}

/// The paths and sizes (in bytes) of a folder's files, without their contents.
pub fn list(conn: &Connection, scope: &str) -> rusqlite::Result<Vec<(String, usize)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, length(CAST(content AS BLOB)) FROM memory_files
         WHERE scope = ?1 ORDER BY path",
    )?;
    let rows = stmt.query_map([scope], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// The files inside directory `dir`, at any depth, in path order.
pub fn files_under(
    conn: &Connection,
    scope: &str,
    dir: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    // Half-open B-tree range (`'/' = 0x2F`, `'0' = 0x30`) avoids `substr()` scan and `LIKE`
    // wildcard escaping (`_`, `%`).
    let lower = format!("{dir}/");
    let upper = format!("{dir}0");
    let mut stmt = conn.prepare_cached(
        "SELECT path, content FROM memory_files
         WHERE scope = ?1 AND path >= ?2 AND path < ?3 ORDER BY path",
    )?;
    let rows = stmt.query_map(params![scope, lower, upper], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    rows.collect()
}

/// Server folders due for a reflection: changed since the last one, which was at least
/// `every` seconds ago. Changes by `bot` (Vivy herself, like during a reflection) don't
/// count, or every reflection would make the next one due. Her mood file doesn't count
/// either: mood checks and `set_mood` rewrite it a few times a day, and a quiet server
/// shouldn't get a reflection for that alone.
pub fn due_reflections(
    conn: &Connection,
    now: i64,
    every: i64,
    bot: u64,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT c.scope FROM memory_changes c
         LEFT JOIN memory_reflections r ON r.scope = c.scope
         WHERE c.scope GLOB 'server:*' AND c.user_id != ?2
           AND c.path != '/memories/vivy/mood.md' AND (r.at IS NULL OR r.at <= ?1)
         GROUP BY c.scope
         HAVING max(c.at) > coalesce(max(r.at), 0)",
    )?;
    let rows = stmt.query_map(params![now - every, bot], |row| row.get(0))?;
    rows.collect()
}

/// Every file of a folder with when it last changed and who asked, in path order, for the
/// sweep.
pub fn sweep_files(conn: &Connection, scope: &str) -> rusqlite::Result<Vec<sweep::File>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, content, updated_at, updated_by FROM memory_files
         WHERE scope = ?1 ORDER BY path",
    )?;
    let rows = stmt.query_map([scope], |row| {
        Ok(sweep::File {
            path: row.get(0)?,
            content: row.get(1)?,
            updated_at: row.get(2)?,
            updated_by: row.get(3)?,
        })
    })?;
    rows.collect()
}

/// The last path a folder's sweep reread, or "" before its first sweep.
pub fn sweep_spot(conn: &Connection, scope: &str) -> rusqlite::Result<String> {
    Ok(conn
        .query_row(
            "SELECT after FROM memory_sweeps WHERE scope = ?1",
            [scope],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

pub fn set_sweep_spot(conn: &Connection, scope: &str, after: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO memory_sweeps (scope, after) VALUES (?1, ?2)
         ON CONFLICT (scope) DO UPDATE SET after = excluded.after",
        params![scope, after],
    )?;
    Ok(())
}

/// For the control panel: changes to any folder since `since`, and the last reflection.
pub fn activity(conn: &Connection, since: i64) -> rusqlite::Result<(i64, Option<i64>)> {
    conn.query_row(
        "SELECT (SELECT count(*) FROM memory_changes WHERE at >= ?1),
                (SELECT max(at) FROM memory_reflections)",
        [since],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// The files changed by people since the last reflection, with who changed them and how
/// often. Excludes the bot's own edits (including the previous reflection's edits) and
/// `mood.md` updates (shown up front anyway), matching [`due_reflections`].
pub fn changes_since_reflection(
    conn: &Connection,
    scope: &str,
    bot: u64,
) -> rusqlite::Result<Vec<(String, u64, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, user_id, count(*) FROM memory_changes
         WHERE scope = ?1 AND user_id != ?2 AND path != '/memories/vivy/mood.md'
           AND at > coalesce((SELECT at FROM memory_reflections WHERE scope = ?1), 0)
         GROUP BY path, user_id ORDER BY path",
    )?;
    let rows = stmt.query_map(params![scope, bot], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    rows.collect()
}

pub fn set_reflected(conn: &Connection, scope: &str, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO memory_reflections (scope, at) VALUES (?1, ?2)
         ON CONFLICT (scope) DO UPDATE SET at = excluded.at",
        params![scope, at],
    )?;
    Ok(())
}

/// Deletes logged changes from before `before`, to keep `memory_changes` from growing
/// forever. A server's changes since its last reflection stay however old they are: the
/// next reflection still lists them (and a server that never reflected keeps them all).
pub fn prune_changes(conn: &Connection, before: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM memory_changes
         WHERE at < ?1 AND (
            scope NOT GLOB 'server:*'
            OR at <= coalesce(
                (SELECT r.at FROM memory_reflections r WHERE r.scope = memory_changes.scope),
                0
            )
         )",
        [before],
    )
}

/// Like [`prune_changes`], and also drops any unreflected/inactive server change older
/// than `stale_before` so inactive guilds cannot accumulate `memory_changes` forever.
pub fn prune_stale_changes(
    conn: &Connection,
    reflected_before: i64,
    stale_before: i64,
) -> rusqlite::Result<usize> {
    let cutoff = reflected_before.max(stale_before);
    conn.execute(
        "DELETE FROM memory_changes
         WHERE at < ?1 AND (
            at < ?3
            OR (at < ?2 AND (
                scope NOT GLOB 'server:*'
                OR at <= coalesce(
                    (SELECT r.at FROM memory_reflections r WHERE r.scope = memory_changes.scope),
                    0
                )
            ))
         )",
        params![cutoff, reflected_before, stale_before],
    )
}

/// The newest version of `path` in any server's folder: (scope, content). Whoever asked
/// for it, Vivy decided to write it through the memory tool, so every version counts.
pub fn newest_file(conn: &Connection, path: &str) -> rusqlite::Result<Option<(String, String)>> {
    conn.prepare_cached(
        "SELECT scope, content FROM memory_files
         WHERE path = ?1 AND scope GLOB 'server:*'
         ORDER BY updated_at DESC LIMIT 1",
    )?
    .query_row([path], |row| Ok((row.get(0)?, row.get(1)?)))
    .optional()
}

/// `path` in every server's folder that has it: (scope, content).
pub fn every_file(conn: &Connection, path: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT scope, content FROM memory_files
         WHERE path = ?1 AND scope GLOB 'server:*' ORDER BY scope",
    )?;
    let rows = stmt.query_map([path], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// The name of the picture in `slot` ("avatar" or "banner") Vivy has in `guild`, like
/// "happy", and when it was set.
pub fn picture(
    conn: &Connection,
    guild: u64,
    slot: &str,
) -> rusqlite::Result<Option<(String, i64)>> {
    conn.query_row(
        "SELECT name, at FROM memory_pictures WHERE guild_id = ?1 AND slot = ?2",
        params![guild, slot],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

pub fn set_picture(
    conn: &Connection,
    guild: u64,
    slot: &str,
    name: &str,
    fingerprint: &str,
    at: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO memory_pictures (guild_id, slot, name, fingerprint, at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (guild_id, slot) DO UPDATE SET
            name = excluded.name, fingerprint = excluded.fingerprint, at = excluded.at",
        params![guild, slot, name, fingerprint, at],
    )?;
    Ok(())
}

/// When the mood in `scope` was last checked (or rewritten by the reflection).
pub fn mood_checked_at(conn: &Connection, scope: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT at FROM memory_mood_checks WHERE scope = ?1",
        [scope],
        |row| row.get(0),
    )
    .optional()
}

pub fn set_mood_checked(conn: &Connection, scope: &str, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO memory_mood_checks (scope, at) VALUES (?1, ?2)
         ON CONFLICT (scope) DO UPDATE SET at = excluded.at",
        params![scope, at],
    )?;
    Ok(())
}

/// The files changed since `since`, with their current text (`None` if deleted).
pub fn changed_since(
    conn: &Connection,
    scope: &str,
    since: i64,
) -> rusqlite::Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT c.path, f.content FROM memory_changes c
         LEFT JOIN memory_files f ON f.scope = c.scope AND f.path = c.path
         WHERE c.scope = ?1 AND c.at > ?2 ORDER BY c.path",
    )?;
    let rows = stmt.query_map(params![scope, since], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// Whether anyone but the bot itself (`bot`) changed a note in `scope` since `since`. Her
/// mood file doesn't count: the mood checks rewrite it every few hours.
pub fn people_changed_since(
    conn: &Connection,
    scope: &str,
    since: i64,
    bot: u64,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM memory_changes
         WHERE scope = ?1 AND at > ?2 AND user_id != ?3 AND path != '/memories/vivy/mood.md')",
        params![scope, since, bot],
        |row| row.get(0),
    )
}

/// When the diary was last posted in `channel`.
pub fn diary_posted_at(conn: &Connection, channel: u64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT at FROM memory_diaries WHERE channel_id = ?1",
        [channel],
        |row| row.get(0),
    )
    .optional()
}

pub fn set_diary_posted(conn: &Connection, channel: u64, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO memory_diaries (channel_id, at) VALUES (?1, ?2)
         ON CONFLICT (channel_id) DO UPDATE SET at = excluded.at",
        params![channel, at],
    )?;
    Ok(())
}

/// Files and folders in use, for the control panel.
pub fn stats(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    conn.query_row(
        "SELECT count(*), count(DISTINCT scope) FROM memory_files",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::core::db::migrate(&mut conn, "memory", MIGRATIONS).unwrap();
        conn
    }

    #[test]
    fn keeps_the_sweep_spot_and_file_sources() {
        let conn = db();
        assert_eq!(sweep_spot(&conn, "server:1").unwrap(), "");
        set_sweep_spot(&conn, "server:1", "/memories/b.md").unwrap();
        set_sweep_spot(&conn, "server:1", "/memories/c.md").unwrap();
        assert_eq!(sweep_spot(&conn, "server:1").unwrap(), "/memories/c.md");
        assert_eq!(sweep_spot(&conn, "server:2").unwrap(), "");

        let mut folder = Folder::new();
        folder.insert("/memories/b.md".into(), "two".into());
        folder.insert("/memories/a.md".into(), "one".into());
        save(&conn, "server:1", &Folder::new(), &folder, 7, 100).unwrap();
        let files = sweep_files(&conn, "server:1").unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "/memories/a.md");
        assert_eq!((files[0].updated_at, files[0].updated_by), (100, 7));
    }

    #[test]
    fn saves_only_changes_and_logs_them() {
        let conn = db();
        let empty = Folder::new();
        let mut one = Folder::new();
        one.insert("/memories/a.md".into(), "hello".into());
        one.insert("/memories/b.md".into(), "héllo".into());
        assert_eq!(save(&conn, "server:1", &empty, &one, 7, 100).unwrap(), 2);
        assert_eq!(load(&conn, "server:1").unwrap(), one);
        assert!(load(&conn, "server:2").unwrap().is_empty());

        let mut two = one.clone();
        two.remove("/memories/a.md");
        assert_eq!(save(&conn, "server:1", &one, &two, 8, 200).unwrap(), 1);
        assert_eq!(load(&conn, "server:1").unwrap(), two);
        // Sizes are in bytes, like the limits.
        assert_eq!(
            list(&conn, "server:1").unwrap(),
            vec![("/memories/b.md".to_string(), 6)]
        );

        let log: Vec<(String, i64, Option<String>, Option<String>)> = conn
            .prepare("SELECT path, user_id, before, after FROM memory_changes ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(log.len(), 3);
        assert_eq!(
            log[2],
            ("/memories/a.md".into(), 8, Some("hello".into()), None)
        );
        assert_eq!(stats(&conn).unwrap(), (1, 1));
        assert_eq!(
            files_under(&conn, "server:1", "/memories").unwrap(),
            vec![("/memories/b.md".to_string(), "héllo".to_string())]
        );
        assert!(
            files_under(&conn, "server:1", "/memories/b.md")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reflections_are_due_after_changes_once_a_day() {
        let conn = db();
        let day = 24 * 60 * 60;
        let mut one = Folder::new();
        one.insert("/memories/a.md".into(), "x".into());
        save(&conn, "server:1", &Folder::new(), &one, 7, 100).unwrap();
        save(&conn, "dm:9", &Folder::new(), &one, 9, 100).unwrap();
        // DMs never reflect; the server does, since it changed.
        assert_eq!(
            due_reflections(&conn, 200, day, 0).unwrap(),
            vec!["server:1"]
        );
        assert_eq!(
            changes_since_reflection(&conn, "server:1", 5).unwrap(),
            vec![("/memories/a.md".to_string(), 7, 1)]
        );

        set_reflected(&conn, "server:1", 200).unwrap();
        assert!(
            changes_since_reflection(&conn, "server:1", 5)
                .unwrap()
                .is_empty()
        );
        // No changes since: not due, even a day later.
        assert!(
            due_reflections(&conn, 200 + day, day, 0)
                .unwrap()
                .is_empty()
        );
        // Her own changes (bot id 5) don't make it due either, and stay out of the next
        // reflection's change list so they don't eat its 12K budget or skew the sweep.
        let mut mine = one.clone();
        mine.insert("/memories/vivy/notes.md".into(), "likes soup".into());
        save(&conn, "server:1", &one, &mine, 5, 250).unwrap();
        assert!(
            due_reflections(&conn, 200 + day, day, 5)
                .unwrap()
                .is_empty()
        );
        assert!(
            changes_since_reflection(&conn, "server:1", 5)
                .unwrap()
                .is_empty()
        );
        // A mood change from someone else (set_mood in a chat) doesn't either.
        let mut moody = mine.clone();
        moody.insert("/memories/vivy/mood.md".into(), "mood: sleepy".into());
        save(&conn, "server:1", &mine, &moody, 7, 260).unwrap();
        save(&conn, "server:1", &moody, &mine, 7, 270).unwrap();
        assert!(
            due_reflections(&conn, 200 + day, day, 5)
                .unwrap()
                .is_empty()
        );
        assert!(
            changes_since_reflection(&conn, "server:1", 5)
                .unwrap()
                .is_empty()
        );
        // A change, but less than a day after the last reflection: not yet.
        let mut two = mine.clone();
        two.insert("/memories/b.md".into(), "y".into());
        save(&conn, "server:1", &mine, &two, 7, 300).unwrap();
        assert!(due_reflections(&conn, 400, day, 5).unwrap().is_empty());
        assert_eq!(
            due_reflections(&conn, 200 + day, day, 5).unwrap(),
            vec!["server:1"]
        );
        // Only the person's non-mood edit appears in the next reflection's change list.
        assert_eq!(
            changes_since_reflection(&conn, "server:1", 5).unwrap(),
            vec![("/memories/b.md".to_string(), 7, 1)]
        );
    }

    #[test]
    fn newest_files_changes_and_diaries() {
        let conn = db();
        let mood = |text: &str| {
            let mut f = Folder::new();
            f.insert("/memories/vivy/mood.md".into(), text.into());
            f
        };
        save(
            &conn,
            "server:1",
            &Folder::new(),
            &mood("status: old"),
            0,
            100,
        )
        .unwrap();
        save(
            &conn,
            "server:2",
            &Folder::new(),
            &mood("status: new"),
            0,
            200,
        )
        .unwrap();
        // DM folders don't count.
        save(&conn, "dm:3", &Folder::new(), &mood("status: dm"), 3, 300).unwrap();
        assert_eq!(
            newest_file(&conn, "/memories/vivy/mood.md").unwrap(),
            Some(("server:2".to_string(), "status: new".to_string()))
        );
        assert_eq!(newest_file(&conn, "/memories/none").unwrap(), None);

        let mut gone = mood("status: old");
        gone.insert("/memories/a.md".into(), "a".into());
        save(&conn, "server:1", &mood("status: old"), &gone, 0, 150).unwrap();
        save(&conn, "server:1", &gone, &mood("status: old"), 0, 160).unwrap();
        assert_eq!(
            changed_since(&conn, "server:1", 120).unwrap(),
            vec![("/memories/a.md".to_string(), None)]
        );
        assert_eq!(changed_since(&conn, "server:1", 0).unwrap().len(), 2);
        // The diary only counts changes by people, and not to her mood.
        assert!(people_changed_since(&conn, "server:1", 120, 9).unwrap());
        assert!(!people_changed_since(&conn, "server:1", 120, 0).unwrap());
        assert!(!people_changed_since(&conn, "server:1", 160, 9).unwrap());
        assert!(!people_changed_since(&conn, "server:2", 0, 9).unwrap());

        assert_eq!(diary_posted_at(&conn, 5).unwrap(), None);
        set_diary_posted(&conn, 5, 1000).unwrap();
        assert_eq!(diary_posted_at(&conn, 5).unwrap(), Some(1000));

        assert_eq!(
            every_file(&conn, "/memories/vivy/mood.md").unwrap(),
            vec![
                ("server:1".to_string(), "status: old".to_string()),
                ("server:2".to_string(), "status: new".to_string()),
            ]
        );
    }

    #[test]
    fn faces_and_mood_checks() {
        let conn = db();
        assert_eq!(picture(&conn, 1, "avatar").unwrap(), None);
        set_picture(&conn, 1, "avatar", "happy", "aa", 10).unwrap();
        set_picture(&conn, 1, "avatar", "sleepy", "bb", 20).unwrap();
        set_picture(&conn, 1, "banner", "night", "cc", 30).unwrap();
        assert_eq!(
            picture(&conn, 1, "avatar").unwrap(),
            Some(("sleepy".to_string(), 20))
        );
        assert_eq!(
            picture(&conn, 1, "banner").unwrap(),
            Some(("night".to_string(), 30))
        );

        assert_eq!(mood_checked_at(&conn, "server:1").unwrap(), None);
        set_mood_checked(&conn, "server:1", 5).unwrap();
        set_mood_checked(&conn, "server:1", 7).unwrap();
        assert_eq!(mood_checked_at(&conn, "server:1").unwrap(), Some(7));
    }

    #[test]
    fn prunes_old_changes_but_not_unreflected_ones() {
        let conn = db();
        let mut one = Folder::new();
        one.insert("/memories/a.md".into(), "x".into());
        for scope in ["server:1", "server:2", "dm:3"] {
            save(&conn, scope, &Folder::new(), &one, 7, 100).unwrap();
        }
        save(&conn, "server:1", &one, &Folder::new(), 7, 500).unwrap();
        // Server 1 reflected at 200: its change at 100 can go, the one at 500 stays.
        // Server 2 never reflected, so it keeps everything; the DM has no reflections.
        set_reflected(&conn, "server:1", 200).unwrap();
        assert_eq!(prune_changes(&conn, 1000).unwrap(), 2);
        let left: Vec<(String, i64)> = conn
            .prepare("SELECT scope, at FROM memory_changes ORDER BY scope, at")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            left,
            vec![("server:1".to_string(), 500), ("server:2".to_string(), 100)]
        );
        // Nothing is older than the cutoff: nothing goes.
        assert_eq!(prune_changes(&conn, 50).unwrap(), 0);
    }

    #[test]
    fn prunes_stale_unreflected_changes_while_keeping_recent_ones() {
        let conn = db();
        let mut one = Folder::new();
        one.insert("/memories/a.md".into(), "x".into());
        // Unreflected server 1 has an ancient change (100) and a fresher change (400).
        save(&conn, "server:1", &Folder::new(), &one, 7, 100).unwrap();
        save(&conn, "server:1", &one, &Folder::new(), 7, 400).unwrap();
        // Reflected server 2 has a change before reflection (100) and one after (350).
        save(&conn, "server:2", &Folder::new(), &one, 7, 100).unwrap();
        save(&conn, "server:2", &one, &Folder::new(), 7, 350).unwrap();
        set_reflected(&conn, "server:2", 200).unwrap();
        // DM has a change at 350.
        save(&conn, "dm:3", &Folder::new(), &one, 3, 350).unwrap();

        // reflected_before = 500, stale_before = 200:
        // - server:1@100 goes (older than stale_before=200)
        // - server:1@400 stays (unreflected and >= stale_before)
        // - server:2@100 goes (<= reflected_at=200 and < reflected_before=500)
        // - server:2@350 stays (> reflected_at=200 and >= stale_before)
        // - dm:3@350 goes (not a server and < reflected_before=500)
        assert_eq!(prune_stale_changes(&conn, 500, 200).unwrap(), 3);
        let left: Vec<(String, i64)> = conn
            .prepare("SELECT scope, at FROM memory_changes ORDER BY scope, at")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            left,
            vec![("server:1".to_string(), 400), ("server:2".to_string(), 350)]
        );
    }

    #[test]
    fn counts_loads_one_and_syncs_external_content_fts() {
        let conn = db();
        assert_eq!(count_files(&conn, "server:1").unwrap(), 0);
        assert_eq!(load_one(&conn, "server:1", "/memories/a.md").unwrap(), None);

        let mut f1 = Folder::new();
        f1.insert("/memories/a.md".into(), "alpha fox".into());
        f1.insert("/memories/b.md".into(), "beta wolf".into());
        save(&conn, "server:1", &Folder::new(), &f1, 1, 10).unwrap();
        assert_eq!(count_files(&conn, "server:1").unwrap(), 2);
        assert_eq!(
            load_one(&conn, "server:1", "/memories/a.md").unwrap(),
            Some("alpha fox".to_string())
        );

        // Update via ON CONFLICT DO UPDATE (must keep FTS rowid synced without last_insert_rowid).
        let mut f2 = f1.clone();
        f2.insert("/memories/a.md".into(), "gamma lynx".into());
        save(&conn, "server:1", &f1, &f2, 1, 20).unwrap();
        assert!(
            search_fts(&conn, "server:1", "\"fox\"", 10)
                .unwrap()
                .is_empty()
        );
        let hits = search_fts(&conn, "server:1", "\"lynx\"", 10).unwrap();
        assert_eq!(hits, vec![("/memories/a.md".into(), "gamma lynx".into())]);

        // Delete removes from FTS without leaving stale entries.
        let mut f3 = f2.clone();
        f3.remove("/memories/a.md");
        save(&conn, "server:1", &f2, &f3, 1, 30).unwrap();
        assert_eq!(count_files(&conn, "server:1").unwrap(), 1);
        assert!(
            search_fts(&conn, "server:1", "\"lynx\"", 10)
                .unwrap()
                .is_empty()
        );

        optimize_fts(&conn).unwrap();
        conn.execute(
            "INSERT INTO memory_fts(memory_fts) VALUES('integrity-check')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn query_plans_use_v7_indexes_and_glob() {
        let conn = db();
        let explain = |sql: &str| -> Vec<String> {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };

        let activity_plan = explain("SELECT count(*) FROM memory_changes WHERE at >= 100");
        assert!(
            activity_plan
                .iter()
                .any(|d| d.contains("memory_changes_at")),
            "expected memory_changes_at in {activity_plan:?}"
        );

        let prune_plan = explain(
            "DELETE FROM memory_changes
             WHERE at < 500 AND (
                at < 200
                OR (at < 500 AND (
                    scope NOT GLOB 'server:*'
                    OR at <= coalesce(
                        (SELECT r.at FROM memory_reflections r WHERE r.scope = memory_changes.scope),
                        0
                    )
                ))
             )",
        );
        assert!(
            prune_plan.iter().any(|d| d.contains("memory_changes_at")),
            "expected memory_changes_at in {prune_plan:?}"
        );

        let emb_plan = explain(
            "SELECT path, chunk_idx, content_hash FROM memory_embeddings
             WHERE scope = 'server:1' AND model = 'gemini-embedding-001'",
        );
        assert!(
            emb_plan
                .iter()
                .any(|d| d.contains("memory_embeddings_scope_model")),
            "expected memory_embeddings_scope_model in {emb_plan:?}"
        );

        let glob_plan = explain(
            "SELECT scope, content FROM memory_files
             WHERE path = '/memories/vivy/mood.md' AND scope GLOB 'server:*'
             ORDER BY scope",
        );
        assert!(
            glob_plan.iter().all(|d| !d.contains("SCAN")),
            "unexpected table scan in {glob_plan:?}"
        );

        let files_under_plan = explain(
            "SELECT path, content FROM memory_files
             WHERE scope = 'server:1' AND path >= '/memories/people/' AND path < '/memories/people0'
             ORDER BY path",
        );
        assert!(
            files_under_plan
                .iter()
                .all(|d| !d.contains("SCAN") && !d.contains("TEMP B-TREE")),
            "unexpected scan/sort in files_under plan: {files_under_plan:?}"
        );

        let newest_plan = explain(
            "SELECT scope, content FROM memory_files
             WHERE path = '/memories/vivy/mood.md' AND scope GLOB 'server:*'
             ORDER BY updated_at DESC LIMIT 1",
        );
        assert!(
            newest_plan
                .iter()
                .any(|d| d.contains("memory_files_path_updated")),
            "expected memory_files_path_updated in {newest_plan:?}"
        );
        assert!(
            newest_plan
                .iter()
                .all(|d| !d.contains("SCAN") && !d.contains("TEMP B-TREE")),
            "unexpected scan/sort in newest_file plan: {newest_plan:?}"
        );
    }

    #[test]
    fn dirty_scope_tracking_and_files_under_literal_wildcards() {
        let conn = db();
        let mut f = Folder::new();
        f.insert("/memories/100%_real/a_b.md".into(), "ok".into());
        f.insert("/memories/100%_real0/other.md".into(), "no".into());
        save(&conn, "server:88", &Folder::new(), &f, 1, 10).unwrap();

        // Wildcard chars `_` and `%` are treated literally and `/memories/100%_real0` is excluded.
        assert_eq!(
            files_under(&conn, "server:88", "/memories/100%_real").unwrap(),
            vec![("/memories/100%_real/a_b.md".to_string(), "ok".to_string())]
        );

        let s = "server:dirty_test_99";
        assert!(take_scope_dirty(s));
        assert!(!take_scope_dirty(s));
        mark_scope_dirty(s);
        assert!(take_scope_dirty(s));
        assert!(!take_scope_dirty(s));

        // Generation-tracked helpers do not clear dirty prematurely and detect concurrent writes.
        let s2 = "server:dirty_gen_test_100";
        let (dirty0, gen0) = scope_dirty_gen(s2);
        assert!(dirty0);
        assert_eq!(gen0, 0);
        // Second concurrent reader still sees dirty while indexing hasn't finished.
        assert_eq!(scope_dirty_gen(s2), (true, 0));

        // Concurrent mutation while indexing at gen0 advances generation -> stale clean ignored.
        mark_scope_dirty(s2);
        mark_scope_clean_if_gen(s2, gen0);
        let (dirty1, gen1) = scope_dirty_gen(s2);
        assert!(dirty1);
        assert!(gen1 > gen0);

        // Indexing at current generation succeeds in marking clean.
        mark_scope_clean_if_gen(s2, gen1);
        assert_eq!(scope_dirty_gen(s2), (false, gen1));

        // A later mutation makes it dirty again with a newer generation.
        mark_scope_dirty(s2);
        let (dirty2, gen2) = scope_dirty_gen(s2);
        assert!(dirty2);
        assert!(gen2 > gen1);
    }

    #[test]
    fn scopes() {
        assert_eq!(scope(Some(5), 9), "server:5");
        assert_eq!(scope(None, 9), "dm:9");
    }
}
