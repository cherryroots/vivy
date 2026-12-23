//! The chat history: every message the bot answered and every answer it gave.
//!
//! `chat_turns` holds one row per turn. Turns point at the turn they answer or reply to
//! (`parent_id`), so a conversation is the chain from a turn up to its root, and a
//! regenerated answer is a second child of the same question. Rows are never edited,
//! except that an answer's raw output (`native_json`) is cleared once it is
//! [`NATIVE_KEEP_DAYS`] old: see [`forget_old_rounds`].
//!
//! `chat_messages` maps Discord message IDs to turns. A long answer spans several Discord
//! messages, and replying to any of them continues the same conversation.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::ai::Role;
use crate::util::media::MediaKind;

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE chat_turns (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        parent_id INTEGER REFERENCES chat_turns (id),
        role TEXT NOT NULL,               -- 'user' or 'assistant'
        author_id INTEGER NOT NULL,       -- who wrote it; the bot for answers
        channel_id INTEGER NOT NULL,
        content_json TEXT NOT NULL,       -- provider-neutral, see StoredPart
        native_json TEXT,                 -- the provider's raw output, for answers
        provider TEXT,                    -- who wrote an answer: 'openai', ...
        model TEXT,
        continuation_id TEXT,             -- e.g. OpenAI's response ID
        created_at INTEGER NOT NULL
    );
    CREATE INDEX chat_turns_parent ON chat_turns (parent_id);
    CREATE TABLE chat_messages (
        message_id INTEGER PRIMARY KEY,
        turn_id INTEGER NOT NULL REFERENCES chat_turns (id)
    );
    CREATE INDEX chat_messages_turn ON chat_messages (turn_id);",
    // 2: check-ins Vivy planned for herself, and what the server's custom emoji look like.
    "CREATE TABLE chat_follow_ups (
        id INTEGER PRIMARY KEY,
        guild_id INTEGER,                 -- NULL in DMs
        channel_id INTEGER NOT NULL,
        user_id INTEGER NOT NULL,         -- who she checks in with
        message_id INTEGER NOT NULL,      -- the message she planned it from
        note TEXT NOT NULL,               -- what to ask about
        due_at INTEGER NOT NULL,          -- unix seconds
        created_at INTEGER NOT NULL
    );
    CREATE INDEX chat_follow_ups_due ON chat_follow_ups (due_at);
    CREATE TABLE chat_emoji (
        emoji_id INTEGER PRIMARY KEY,
        guild_id INTEGER NOT NULL,
        name TEXT NOT NULL,
        description TEXT NOT NULL
    );",
    // 3: for `look_back_at_answers`, how an answer ended and how long it took.
    "ALTER TABLE chat_turns ADD COLUMN error TEXT;          -- why an answer failed or stopped
    ALTER TABLE chat_turns ADD COLUMN started_at INTEGER;   -- when work on an answer began
    CREATE INDEX chat_turns_channel ON chat_turns (channel_id, role, id);",
    // 4: check-ins are gone (her friends didn't like unprompted messages), and planned ones
    // with them.
    "DROP TABLE chat_follow_ups;",
    // 5: people Vivy leaves alone, her own decision (see `blocklist.rs`).
    "CREATE TABLE ai_blocklist (
        user_id INTEGER PRIMARY KEY,
        reason TEXT NOT NULL,             -- why, in her words
        added_by INTEGER NOT NULL,        -- who asked when she decided it
        added_at INTEGER NOT NULL
    );",
    // 6: what each person on the blocklist loses, comma-separated; NULL for everything.
    "ALTER TABLE ai_blocklist ADD COLUMN features TEXT;",
    // 7: a short gloss for each server emoji, used in lean chime-ins.
    "ALTER TABLE chat_emoji ADD COLUMN short_description TEXT NOT NULL DEFAULT '';",
    // 8: indexes for global recent answers, native_json age pruning, and per-guild emoji lookup.
    "CREATE INDEX IF NOT EXISTS chat_turns_role_id ON chat_turns (role, id);
    CREATE INDEX IF NOT EXISTS chat_turns_native_age ON chat_turns (created_at) WHERE native_json IS NOT NULL;
    CREATE INDEX IF NOT EXISTS chat_emoji_guild ON chat_emoji (guild_id);",
];

/// One piece of a stored turn. Media is kept as a link and downloaded again when an old
/// conversation has to be sent in full.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredPart {
    Text {
        text: String,
    },
    Media {
        url: String,
        kind: StoredKind,
        mime: String,
    },
    /// What the features added to a question when it was asked (see
    /// [`Feature::chat_context`](crate::core::Feature::chat_context)). Kept, so the
    /// question reads the same every time the conversation is sent again.
    Context {
        text: String,
    },
    /// Any other attachment, like a PDF or a spreadsheet.
    File {
        url: String,
        name: String,
        mime: String,
    },
    /// A Discord voice message's audio attachment, kept as a link so history stays small.
    Audio {
        url: String,
        name: String,
        mime: String,
    },
}

/// [`MediaKind`] as stored.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredKind {
    Image,
    Gif,
    Video,
}

impl From<MediaKind> for StoredKind {
    fn from(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Image => StoredKind::Image,
            MediaKind::Gif => StoredKind::Gif,
            MediaKind::Video => StoredKind::Video,
        }
    }
}

impl From<StoredKind> for MediaKind {
    fn from(kind: StoredKind) -> Self {
        match kind {
            StoredKind::Image => MediaKind::Image,
            StoredKind::Gif => MediaKind::Gif,
            StoredKind::Video => MediaKind::Video,
        }
    }
}

/// Which provider wrote an answer, and how to continue from it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Written {
    pub provider: String,
    pub model: String,
    pub continuation_id: Option<String>,
    pub native_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewTurn {
    pub parent_id: Option<i64>,
    pub role: Role,
    pub author_id: u64,
    pub channel_id: u64,
    pub parts: Vec<StoredPart>,
    /// Set for answers.
    pub written: Option<Written>,
    /// For answers: when work on it began (`created_at` is when it was saved, at the end).
    pub started_at: Option<i64>,
    /// For answers that didn't finish: the error, or that ❌ stopped it.
    pub error: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub role: Role,
    pub author_id: u64,
    pub parts: Vec<StoredPart>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub continuation_id: Option<String>,
    /// The provider's raw output, for answers.
    pub native_json: Option<String>,
    pub channel_id: u64,
    pub started_at: Option<i64>,
    pub error: Option<String>,
    pub created_at: i64,
}

/// Lightweight turn metadata for [`recent_answer_summaries`] (omits `native_json`, `model`,
/// and `continuation_id` so scanning across channels avoids loading large blobs).
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerSummary {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub author_id: u64,
    pub channel_id: u64,
    pub parts: Vec<StoredPart>,
    pub provider: Option<String>,
    pub started_at: Option<i64>,
    pub error: Option<String>,
    pub created_at: i64,
}

const MAX_NATIVE_DATA_BYTES: usize = 4096;
const OMITTED_MEDIA_BYTES: &str = "[omitted media bytes]";

/// Replaces oversized inline `"data"` strings (> 4 KiB, e.g. base64 tool-result images)
/// with `"[omitted media bytes]"` before persisting `native_json` so history stays compact
/// while preserving tool calls, text outputs, and thinking signatures.
fn strip_large_media_blobs(raw: &str) -> Cow<'_, str> {
    if raw.len() <= MAX_NATIVE_DATA_BYTES || !raw.contains("\"data\"") {
        return Cow::Borrowed(raw);
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Cow::Borrowed(raw);
    };
    if redact_large_data(&mut value) {
        match serde_json::to_string(&value) {
            Ok(serialized) => Cow::Owned(serialized),
            Err(_) => Cow::Borrowed(raw),
        }
    } else {
        Cow::Borrowed(raw)
    }
}

fn redact_large_data(value: &mut serde_json::Value) -> bool {
    let mut changed = false;
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                changed |= redact_large_data(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if key == "data"
                    && let serde_json::Value::String(s) = val
                    && s.len() > MAX_NATIVE_DATA_BYTES
                {
                    *s = OMITTED_MEDIA_BYTES.to_string();
                    changed = true;
                    continue;
                }
                changed |= redact_large_data(val);
            }
        }
        _ => {}
    }
    changed
}

/// Adds a turn and links its Discord messages to it. Linking a message that already
/// belongs to a turn moves it (a regenerated answer reuses the old answer's messages).
pub fn add_turn(conn: &mut Connection, turn: &NewTurn, messages: &[u64]) -> anyhow::Result<i64> {
    let role = match turn.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let written = turn.written.as_ref();
    let native_json = written
        .and_then(|w| w.native_json.as_deref())
        .map(strip_large_media_blobs);
    let parts_json = serde_json::to_string(&turn.parts)?;
    let provider = written
        .map(|w| w.provider.as_str())
        .filter(|s| !s.is_empty());
    let model = written.map(|w| w.model.as_str()).filter(|s| !s.is_empty());
    let continuation_id = written.and_then(|w| w.continuation_id.as_deref());

    let tx = conn.transaction()?;
    {
        let mut insert_turn = tx.prepare_cached(
            "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json,
                                     native_json, provider, model, continuation_id, created_at,
                                     started_at, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        insert_turn.execute(params![
            turn.parent_id,
            role,
            turn.author_id,
            turn.channel_id,
            parts_json,
            native_json.as_deref(),
            provider,
            model,
            continuation_id,
            turn.created_at,
            turn.started_at,
            turn.error,
        ])?;
    }
    let id = tx.last_insert_rowid();
    {
        let mut insert_msg = tx.prepare_cached(
            "INSERT OR REPLACE INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
        )?;
        for message in messages {
            insert_msg.execute(params![message, id])?;
        }
    }
    tx.commit()?;
    Ok(id)
}

/// Adds parts to the end of a stored turn.
pub fn add_parts(conn: &Connection, turn_id: i64, parts: &[StoredPart]) -> anyhow::Result<()> {
    let content: String = conn.query_row(
        "SELECT content_json FROM chat_turns WHERE id = ?1",
        [turn_id],
        |row| row.get(0),
    )?;
    let mut stored: Vec<StoredPart> = serde_json::from_str(&content)?;
    stored.extend_from_slice(parts);
    conn.execute(
        "UPDATE chat_turns SET content_json = ?1 WHERE id = ?2",
        params![serde_json::to_string(&stored)?, turn_id],
    )?;
    Ok(())
}

/// The turn a Discord message belongs to.
pub fn turn_for_message(conn: &Connection, message_id: u64) -> anyhow::Result<Option<Turn>> {
    let mut stmt =
        conn.prepare_cached("SELECT turn_id FROM chat_messages WHERE message_id = ?1")?;
    let turn_id: Option<i64> = stmt.query_row([message_id], |row| row.get(0)).optional()?;
    match turn_id {
        Some(id) => get_turn(conn, id),
        None => Ok(None),
    }
}

pub fn get_turn(conn: &Connection, id: i64) -> anyhow::Result<Option<Turn>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, parent_id, role, author_id, content_json, provider, model,
                continuation_id, native_json, channel_id, started_at, error, created_at
         FROM chat_turns WHERE id = ?1",
    )?;
    let row = stmt.query_row([id], read_row).optional()?;
    row.map(into_turn).transpose()
}

/// Fetches multiple turns in batched `WHERE id IN (...)` queries, keyed by turn ID.
pub fn turns_by_ids(
    conn: &Connection,
    ids: &[i64],
) -> anyhow::Result<std::collections::HashMap<i64, Turn>> {
    let mut found = std::collections::HashMap::new();
    let mut unique: Vec<i64> = ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(found);
    }
    for chunk in unique.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!("SELECT {TURN_COLUMNS} FROM chat_turns WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), read_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for row in rows {
            let turn = into_turn(row)?;
            found.insert(turn.id, turn);
        }
    }
    Ok(found)
}

/// Fetches `native_json` for a small set of turn IDs in batched `WHERE id IN (...)` queries.
pub fn native_jsons_by_ids(
    conn: &Connection,
    ids: &[i64],
) -> anyhow::Result<std::collections::HashMap<i64, String>> {
    let mut found = std::collections::HashMap::new();
    let mut unique: Vec<i64> = ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(found);
    }
    for chunk in unique.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT id, native_json FROM chat_turns WHERE id IN ({placeholders}) AND native_json IS NOT NULL"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, native) = row?;
            found.insert(id, native);
        }
    }
    Ok(found)
}

/// Her answers, newest first: in one channel or everywhere, and only those older than
/// answer `before` when it's given.
#[cfg(test)]
pub fn recent_answers(
    conn: &Connection,
    channel: Option<u64>,
    before: Option<i64>,
    limit: usize,
) -> anyhow::Result<Vec<Turn>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let rows = match (channel, before) {
        (Some(ch), Some(before_id)) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, role, author_id, content_json, provider, model,
                        continuation_id, native_json, channel_id, started_at, error, created_at
                 FROM chat_turns
                 WHERE channel_id = ?1 AND role = 'assistant' AND id < ?2
                 ORDER BY id DESC LIMIT ?3",
            )?;
            stmt.query_map(params![ch, before_id, limit as i64], read_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        (Some(ch), None) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, role, author_id, content_json, provider, model,
                        continuation_id, native_json, channel_id, started_at, error, created_at
                 FROM chat_turns
                 WHERE channel_id = ?1 AND role = 'assistant'
                 ORDER BY id DESC LIMIT ?2",
            )?;
            stmt.query_map(params![ch, limit as i64], read_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        (None, Some(before_id)) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, role, author_id, content_json, provider, model,
                        continuation_id, native_json, channel_id, started_at, error, created_at
                 FROM chat_turns
                 WHERE role = 'assistant' AND id < ?1
                 ORDER BY id DESC LIMIT ?2",
            )?;
            stmt.query_map(params![before_id, limit as i64], read_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        (None, None) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, role, author_id, content_json, provider, model,
                        continuation_id, native_json, channel_id, started_at, error, created_at
                 FROM chat_turns
                 WHERE role = 'assistant'
                 ORDER BY id DESC LIMIT ?1",
            )?;
            stmt.query_map(params![limit as i64], read_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    rows.into_iter().map(into_turn).collect()
}

/// Lightweight version of [`recent_answers`] for `look_back_at_answers` listings, skipping
/// `native_json`, `model`, and `continuation_id` for discarded rows.
pub fn recent_answer_summaries(
    conn: &Connection,
    channel: Option<u64>,
    before: Option<i64>,
    limit: usize,
) -> anyhow::Result<Vec<AnswerSummary>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let rows = match (channel, before) {
        (Some(ch), Some(before_id)) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, author_id, channel_id, content_json, provider,
                        started_at, error, created_at
                 FROM chat_turns
                 WHERE channel_id = ?1 AND role = 'assistant' AND id < ?2
                 ORDER BY id DESC LIMIT ?3",
            )?;
            stmt.query_map(params![ch, before_id, limit as i64], read_summary_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        (Some(ch), None) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, author_id, channel_id, content_json, provider,
                        started_at, error, created_at
                 FROM chat_turns
                 WHERE channel_id = ?1 AND role = 'assistant'
                 ORDER BY id DESC LIMIT ?2",
            )?;
            stmt.query_map(params![ch, limit as i64], read_summary_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        (None, Some(before_id)) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, author_id, channel_id, content_json, provider,
                        started_at, error, created_at
                 FROM chat_turns
                 WHERE role = 'assistant' AND id < ?1
                 ORDER BY id DESC LIMIT ?2",
            )?;
            stmt.query_map(params![before_id, limit as i64], read_summary_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        (None, None) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, parent_id, author_id, channel_id, content_json, provider,
                        started_at, error, created_at
                 FROM chat_turns
                 WHERE role = 'assistant'
                 ORDER BY id DESC LIMIT ?1",
            )?;
            stmt.query_map(params![limit as i64], read_summary_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    rows.into_iter().map(into_summary).collect()
}

/// The newest answer to a question turn.
pub fn answer_to(conn: &Connection, question_id: i64) -> anyhow::Result<Option<Turn>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, parent_id, role, author_id, content_json, provider, model,
                continuation_id, native_json, channel_id, started_at, error, created_at
         FROM chat_turns
         WHERE parent_id = ?1 AND role = 'assistant' ORDER BY id DESC LIMIT 1",
    )?;
    let row = stmt.query_row([question_id], read_row).optional()?;
    row.map(into_turn).transpose()
}

/// The newest assistant turn in `channel_id` that answered a question by `author_id` and
/// still has at least one recorded Discord message, together with its message IDs in order.
pub fn latest_answer_for_user(
    conn: &Connection,
    channel_id: u64,
    author_id: u64,
    bot_id: u64,
) -> anyhow::Result<Option<(Turn, Vec<u64>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.parent_id, a.role, a.author_id, a.content_json, a.provider, a.model,
                a.continuation_id, a.native_json, a.channel_id, a.started_at, a.error, a.created_at
         FROM chat_turns a
         JOIN chat_turns q ON q.id = a.parent_id
         WHERE a.channel_id = ?1
           AND a.role = 'assistant'
           AND a.author_id = ?2
           AND q.author_id = ?3
           AND EXISTS (SELECT 1 FROM chat_messages m WHERE m.turn_id = a.id)
         ORDER BY a.id DESC
         LIMIT 1",
    )?;
    let row = stmt
        .query_row(params![channel_id, bot_id, author_id], read_row)
        .optional()?;
    let Some(turn) = row.map(into_turn).transpose()? else {
        return Ok(None);
    };
    let ids = messages_of(conn, turn.id)?;
    Ok(Some((turn, ids)))
}

/// Updates the stored text of an edited assistant turn and clears any provider
/// `continuation_id` and `native_json` so future replies see the edited text rather than
/// stale pre-edit output.
///
/// For single-message answers, replaces the text part directly. For multi-message answers,
/// replaces `old_chunk` only when it occurs uniquely inside a text part (otherwise leaves
/// the stored text untouched while still clearing stale continuation state).
pub fn update_turn_text(
    conn: &Connection,
    turn_id: i64,
    old_chunk: &str,
    new_chunk: &str,
    single_message: bool,
) -> anyhow::Result<bool> {
    let content: Option<String> = conn
        .query_row(
            "SELECT content_json FROM chat_turns WHERE id = ?1",
            [turn_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(content) = content else {
        return Ok(false);
    };
    let mut stored: Vec<StoredPart> = serde_json::from_str(&content)?;
    let mut replaced = false;
    if single_message {
        if let Some(StoredPart::Text { text }) = stored
            .iter_mut()
            .find(|p| matches!(p, StoredPart::Text { .. }))
        {
            *text = new_chunk.to_string();
            replaced = true;
        } else {
            stored.push(StoredPart::Text {
                text: new_chunk.to_string(),
            });
            replaced = true;
        }
    } else if !old_chunk.is_empty() {
        let total_matches: usize = stored
            .iter()
            .filter_map(|p| match p {
                StoredPart::Text { text } => Some(text.matches(old_chunk).count()),
                _ => None,
            })
            .sum();
        if total_matches == 1 {
            for part in &mut stored {
                if let StoredPart::Text { text } = part
                    && text.contains(old_chunk)
                {
                    *text = text.replacen(old_chunk, new_chunk, 1);
                    replaced = true;
                    break;
                }
            }
        }
    }
    if replaced {
        conn.execute(
            "UPDATE chat_turns
             SET content_json = ?1, continuation_id = NULL, native_json = NULL
             WHERE id = ?2",
            params![serde_json::to_string(&stored)?, turn_id],
        )?;
    } else {
        conn.execute(
            "UPDATE chat_turns
             SET continuation_id = NULL, native_json = NULL
             WHERE id = ?1",
            [turn_id],
        )?;
    }
    Ok(replaced)
}

/// The Discord messages of a turn, in order.
pub fn messages_of(conn: &Connection, turn_id: i64) -> anyhow::Result<Vec<u64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT message_id FROM chat_messages WHERE turn_id = ?1 ORDER BY message_id",
    )?;
    let ids = stmt
        .query_map([turn_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Removes deleted Discord message IDs from `chat_messages` while keeping `chat_turns`
/// intact (so `look_back_at_answers` and parent links stay valid, and lookups for the
/// latest live reply skip already-deleted messages).
pub fn unlink_messages(conn: &Connection, message_ids: &[u64]) -> rusqlite::Result<usize> {
    if message_ids.is_empty() {
        return Ok(0);
    }
    let mut removed = 0;
    let mut stmt = conn.prepare_cached("DELETE FROM chat_messages WHERE message_id = ?1")?;
    for &id in message_ids {
        removed += stmt.execute([id])?;
    }
    Ok(removed)
}

/// A turn and the turns above it, oldest first, at most `limit` long.
pub fn chain(conn: &Connection, turn_id: i64, limit: usize) -> anyhow::Result<Vec<Turn>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE chain_ids(id, parent_id, depth) AS (
             SELECT id, parent_id, 0
             FROM chat_turns
             WHERE id = ?1
             UNION ALL
             SELECT t.id, t.parent_id, c.depth + 1
             FROM chat_turns t
             JOIN chain_ids c ON t.id = c.parent_id
             WHERE c.depth + 1 < ?2
         )
         SELECT t.id, t.parent_id, t.role, t.author_id, t.content_json, t.provider, t.model,
                t.continuation_id, t.native_json, t.channel_id, t.started_at, t.error, t.created_at
         FROM chain_ids c
         JOIN chat_turns t ON t.id = c.id
         ORDER BY c.depth DESC",
    )?;
    let rows = stmt
        .query_map(params![turn_id, limit as i64], read_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(into_turn).collect()
}

/// How long an answer's raw provider output (`native_json`) is kept.
pub const NATIVE_KEEP_DAYS: i64 = 60;

/// Clears the raw output (`native_json`: thinking, tool calls and their results) of answers
/// written before `before`. It is only needed to replay recent conversations exactly; an
/// answer without it is sent again as its text, like one from another provider. Returns
/// how many answers were cleared.
pub fn forget_old_rounds(conn: &Connection, before: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE chat_turns SET native_json = NULL
         WHERE native_json IS NOT NULL AND created_at < ?1",
        [before],
    )
}

/// The columns [`read_row`] reads, in its order.
const TURN_COLUMNS: &str = "id, parent_id, role, author_id, content_json, provider, model,
    continuation_id, native_json, channel_id, started_at, error, created_at";

/// A row as SQLite returns it; [`into_turn`] then reads the JSON, which can fail in its
/// own way.
fn read_row(row: &Row) -> rusqlite::Result<(Turn, String)> {
    let role: String = row.get(2)?;
    let turn = Turn {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        role: if role == "assistant" {
            Role::Assistant
        } else {
            Role::User
        },
        author_id: row.get(3)?,
        parts: Vec::new(),
        provider: row.get(5)?,
        model: row.get(6)?,
        continuation_id: row.get(7)?,
        native_json: row.get(8)?,
        channel_id: row.get(9)?,
        started_at: row.get(10)?,
        error: row.get(11)?,
        created_at: row.get(12)?,
    };
    Ok((turn, row.get(4)?))
}

fn into_turn((mut turn, content): (Turn, String)) -> anyhow::Result<Turn> {
    turn.parts = serde_json::from_str(&content)?;
    Ok(turn)
}

fn read_summary_row(row: &Row) -> rusqlite::Result<(AnswerSummary, String)> {
    let summary = AnswerSummary {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        author_id: row.get(2)?,
        channel_id: row.get(3)?,
        parts: Vec::new(),
        provider: row.get(5)?,
        started_at: row.get(6)?,
        error: row.get(7)?,
        created_at: row.get(8)?,
    };
    Ok((summary, row.get(4)?))
}

fn into_summary((mut summary, content): (AnswerSummary, String)) -> anyhow::Result<AnswerSummary> {
    summary.parts = serde_json::from_str(&content)?;
    Ok(summary)
}

/// For the control panel: answers given so far.
pub fn answers(conn: &Connection) -> rusqlite::Result<i64> {
    conn.prepare_cached("SELECT count(*) FROM chat_turns WHERE role = 'assistant'")?
        .query_row([], |row| row.get(0))
}

/// What a server's custom emoji looks like: a full sentence and a short gloss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmojiDescription {
    pub description: String,
    pub short_description: String,
}

/// The emoji of a server that have a description, by ID.
pub fn emoji_descriptions(
    conn: &Connection,
    guild: u64,
) -> rusqlite::Result<std::collections::HashMap<u64, EmojiDescription>> {
    let mut stmt = conn.prepare_cached(
        "SELECT emoji_id, description, short_description FROM chat_emoji WHERE guild_id = ?1",
    )?;
    let rows = stmt.query_map([guild], |row| {
        Ok((
            row.get(0)?,
            EmojiDescription {
                description: row.get(1)?,
                short_description: row.get(2)?,
            },
        ))
    })?;
    rows.collect()
}

pub fn set_emoji_description(
    conn: &Connection,
    emoji: u64,
    guild: u64,
    name: &str,
    description: &str,
    short_description: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO chat_emoji (emoji_id, guild_id, name, description, short_description)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (emoji_id) DO UPDATE SET name = excluded.name,
            description = excluded.description,
            short_description = excluded.short_description",
        params![emoji, guild, name, description, short_description],
    )?;
    Ok(())
}

/// Updates only the short gloss of an existing emoji row (for backfilling old rows).
pub fn set_emoji_short_description(
    conn: &Connection,
    emoji: u64,
    short_description: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE chat_emoji SET short_description = ?1 WHERE emoji_id = ?2",
        params![short_description, emoji],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    fn new_turn(parent_id: Option<i64>, role: Role, text: &str) -> NewTurn {
        NewTurn {
            parent_id,
            role,
            author_id: 1,
            channel_id: 2,
            parts: vec![StoredPart::Text { text: text.into() }],
            written: (role == Role::Assistant).then(|| Written {
                provider: "openai".into(),
                model: "m".into(),
                continuation_id: Some(format!("resp_{text}")),
                native_json: Some("[]".into()),
            }),
            started_at: None,
            error: None,
            created_at: 0,
        }
    }

    #[test]
    fn old_rounds_are_forgotten() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let mut old = new_turn(None, Role::Assistant, "old");
        old.created_at = 100;
        let old = add_turn(&mut conn, &old, &[]).unwrap();
        let mut recent = new_turn(None, Role::Assistant, "recent");
        recent.created_at = 300;
        let recent = add_turn(&mut conn, &recent, &[]).unwrap();

        assert_eq!(forget_old_rounds(&conn, 200).unwrap(), 1);
        let old = get_turn(&conn, old).unwrap().unwrap();
        assert_eq!(old.native_json, None);
        // The rest of the answer stays.
        assert_eq!(old.continuation_id.as_deref(), Some("resp_old"));
        assert!(
            get_turn(&conn, recent)
                .unwrap()
                .unwrap()
                .native_json
                .is_some()
        );
        // Nothing left to clear.
        assert_eq!(forget_old_rounds(&conn, 200).unwrap(), 0);
    }

    #[test]
    fn emoji_descriptions_by_server() {
        let conn = test_connection("chat", MIGRATIONS);
        set_emoji_description(&conn, 10, 1, "pog", "a surprised face", "surprised hype").unwrap();
        set_emoji_description(
            &conn,
            10,
            1,
            "pog2",
            "a very surprised face",
            "very surprised hype",
        )
        .unwrap();
        set_emoji_description(&conn, 11, 2, "kek", "laughing", "hard laugh").unwrap();
        let first = emoji_descriptions(&conn, 1).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[&10],
            EmojiDescription {
                description: "a very surprised face".into(),
                short_description: "very surprised hype".into(),
            }
        );

        set_emoji_short_description(&conn, 10, "shocked excitement").unwrap();
        let updated = emoji_descriptions(&conn, 1).unwrap();
        assert_eq!(updated[&10].description, "a very surprised face");
        assert_eq!(updated[&10].short_description, "shocked excitement");
    }

    #[test]
    fn migration_7_adds_short_description_defaulting_empty() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..6] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute(
            "INSERT INTO chat_emoji (emoji_id, guild_id, name, description)
             VALUES (42, 1, 'smug', 'A smug cat grinning at a joke.')",
            [],
        )
        .unwrap();

        conn.execute_batch(MIGRATIONS[6]).unwrap();

        let rows = emoji_descriptions(&conn, 1).unwrap();
        assert_eq!(
            rows[&42],
            EmojiDescription {
                description: "A smug cat grinning at a joke.".into(),
                short_description: String::new(),
            }
        );
    }

    #[test]
    fn chains_and_messages() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let question = add_turn(&mut conn, &new_turn(None, Role::User, "q"), &[10]).unwrap();
        let answer = add_turn(
            &mut conn,
            &new_turn(Some(question), Role::Assistant, "a"),
            &[11, 12],
        )
        .unwrap();
        let follow_up =
            add_turn(&mut conn, &new_turn(Some(answer), Role::User, "f"), &[13]).unwrap();

        // Any part of a long answer finds the answer.
        let found = turn_for_message(&conn, 12).unwrap().unwrap();
        assert_eq!(found.id, answer);
        assert_eq!(found.continuation_id.as_deref(), Some("resp_a"));
        assert_eq!(messages_of(&conn, answer).unwrap(), [11, 12]);

        let chain = chain(&conn, follow_up, 50).unwrap();
        assert_eq!(
            chain.iter().map(|t| t.id).collect::<Vec<_>>(),
            [question, answer, follow_up]
        );
        assert_eq!(chain[0].provider, None);
        assert_eq!(super::chain(&conn, follow_up, 2).unwrap().len(), 2);

        // A regenerated answer takes over the old answer's messages.
        let again = add_turn(
            &mut conn,
            &new_turn(Some(question), Role::Assistant, "b"),
            &[11],
        )
        .unwrap();
        assert_eq!(turn_for_message(&conn, 11).unwrap().unwrap().id, again);
        assert_eq!(turn_for_message(&conn, 12).unwrap().unwrap().id, answer);
    }

    #[test]
    fn recent_answers_by_channel() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let question = add_turn(&mut conn, &new_turn(None, Role::User, "q"), &[10]).unwrap();
        let mut first = new_turn(Some(question), Role::Assistant, "a");
        first.started_at = Some(5);
        first.error = Some("stopped with ❌".into());
        let first = add_turn(&mut conn, &first, &[11]).unwrap();
        let mut elsewhere = new_turn(None, Role::Assistant, "b");
        elsewhere.channel_id = 3;
        let elsewhere = add_turn(&mut conn, &elsewhere, &[]).unwrap();
        let again = add_turn(
            &mut conn,
            &new_turn(Some(question), Role::Assistant, "c"),
            &[],
        )
        .unwrap();

        let ids = |turns: Vec<Turn>| turns.iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(
            ids(recent_answers(&conn, None, None, 10).unwrap()),
            [again, elsewhere, first]
        );
        assert_eq!(
            ids(recent_answers(&conn, Some(2), None, 10).unwrap()),
            [again, first]
        );
        assert_eq!(
            ids(recent_answers(&conn, Some(2), Some(again), 10).unwrap()),
            [first]
        );
        assert_eq!(ids(recent_answers(&conn, None, None, 1).unwrap()), [again]);

        let saved = get_turn(&conn, first).unwrap().unwrap();
        assert_eq!(saved.started_at, Some(5));
        assert_eq!(saved.error.as_deref(), Some("stopped with ❌"));
        assert_eq!(saved.channel_id, 2);
        // A question leads to its newest answer.
        assert_eq!(answer_to(&conn, question).unwrap().unwrap().id, again);
        assert!(answer_to(&conn, again).unwrap().is_none());
    }

    #[test]
    fn parts_round_trip() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let mut turn = new_turn(None, Role::User, "look");
        turn.parts.push(StoredPart::Media {
            url: "https://x/a.png".into(),
            kind: StoredKind::Image,
            mime: "image/png".into(),
        });
        turn.parts.push(StoredPart::Audio {
            url: "https://x/voice-message.ogg".into(),
            name: "voice-message.ogg".into(),
            mime: "audio/ogg".into(),
        });
        let id = add_turn(&mut conn, &turn, &[1]).unwrap();
        assert_eq!(get_turn(&conn, id).unwrap().unwrap().parts, turn.parts);

        let context = StoredPart::Context {
            text: "<memory_files/>".into(),
        };
        add_parts(&conn, id, std::slice::from_ref(&context)).unwrap();
        turn.parts.push(context);
        assert_eq!(get_turn(&conn, id).unwrap().unwrap().parts, turn.parts);
    }

    #[test]
    fn add_turn_strips_oversized_media_data_and_preserves_native_round_parsing() {
        let mut conn = test_connection("chat", MIGRATIONS);
        let big = "A".repeat(5000);
        let small = "AQID";
        let native = serde_json::json!([
            {
                "output": [
                    {"type": "tool_use", "id": "t1", "name": "look_at_profile_picture", "input": {}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": big}},
                    {"type": "text", "text": "Here you go."}
                ],
                "results": [
                    {
                        "call_id": "t1",
                        "output": "ok",
                        "images": [
                            {"mime": "image/png", "data": big},
                            {"mime": "image/jpeg", "data": small}
                        ]
                    }
                ]
            }
        ])
        .to_string();

        let mut turn = new_turn(None, Role::Assistant, "Here you go.");
        turn.written = Some(Written {
            provider: "claude".into(),
            model: "claude-opus-5-5".into(),
            continuation_id: None,
            native_json: Some(native),
        });
        let id = add_turn(&mut conn, &turn, &[99]).unwrap();
        let saved = get_turn(&conn, id).unwrap().unwrap();
        let persisted = saved.native_json.as_deref().unwrap();
        assert!(!persisted.contains(&"A".repeat(5000)));
        assert!(persisted.contains(OMITTED_MEDIA_BYTES));

        let rounds = crate::ai::NativeRound::parse_list(persisted)
            .expect("NativeRound::parse_list must succeed on stripped native_json");
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0].results.len(), 1);
        assert_eq!(rounds[0].results[0].images.len(), 1);
        assert_eq!(rounds[0].results[0].images[0].mime, "image/jpeg");
        assert_eq!(&*rounds[0].results[0].images[0].data, &[1, 2, 3]);
    }

    #[test]
    fn chain_handles_zero_limit_and_out_of_order_ids() {
        let conn = test_connection("chat", MIGRATIONS);
        // Insert with explicit out-of-order IDs (child ID < parent ID).
        conn.execute(
            "INSERT INTO chat_turns (id, parent_id, role, author_id, channel_id, content_json, created_at)
             VALUES (100, NULL, 'user', 1, 2, '[{\"type\":\"text\",\"text\":\"root\"}]', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_turns (id, parent_id, role, author_id, channel_id, content_json, created_at)
             VALUES (50, 100, 'assistant', 2, 2, '[{\"type\":\"text\",\"text\":\"mid\"}]', 2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_turns (id, parent_id, role, author_id, channel_id, content_json, created_at)
             VALUES (75, 50, 'user', 1, 2, '[{\"type\":\"text\",\"text\":\"leaf\"}]', 3)",
            [],
        )
        .unwrap();

        assert!(chain(&conn, 75, 0).unwrap().is_empty());
        let full: Vec<i64> = chain(&conn, 75, 10)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(full, [100, 50, 75]);
        let capped: Vec<i64> = chain(&conn, 75, 2)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(capped, [50, 75]);
    }
}
