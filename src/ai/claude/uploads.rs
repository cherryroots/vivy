//! Which pictures and files are already uploaded to Claude's Files API, kept in SQLite.
//!
//! Every request sends the whole conversation, with pictures and files by `file_id`. If the
//! same picture got a new `file_id` after a restart, the request would change partway and
//! the prompt cache would miss from there on. So the IDs are saved in `claude_uploads`
//! (by [`ContentKey`], what the bytes hash to), and the same content keeps its ID until the
//! upload expires.
//!
//! Uploads expire (see `UPLOAD_LIFETIME` in `mod.rs`), and can be deleted in the Console.
//! An ID is reused until a day before it expires; one that turns out to be gone anyway is
//! dropped with [`Uploads::forget`] and the file is uploaded again.
//!
//! In tests (no database) the IDs are only kept in memory.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{OptionalExtension, params};
use tracing::warn;

use super::ContentKey;
use crate::core::db::Db;

/// The `claude` owner's tables, run at startup with every other owner's (see `main.rs`).
pub const MIGRATIONS: &[&str] = &[
    // 1: Files API uploads by content. `content` is a `ContentKey` as text, `expires_at` is
    // seconds since 1970 (UTC).
    "CREATE TABLE claude_uploads (
        content TEXT PRIMARY KEY,
        file_id TEXT NOT NULL,
        expires_at INTEGER NOT NULL
    );",
    // 2: pictures are named by their bytes now (they were all image.png), and that name is
    // what they're called in the code execution container. Forget the old uploads so
    // they're uploaded again under the new names.
    "DELETE FROM claude_uploads;",
    // 3: indexes for forget-by-file-id and expiration pruning.
    "CREATE INDEX IF NOT EXISTS claude_uploads_file_id ON claude_uploads (file_id);
     CREATE INDEX IF NOT EXISTS claude_uploads_expires ON claude_uploads (expires_at);",
];

/// An upload isn't reused in the last day before it expires, so it can't expire halfway
/// through an answer.
const REUSE_MARGIN: TimeDelta = TimeDelta::days(1);
/// Maximum number of upload entries retained in memory.
const MAX_KNOWN_UPLOADS: usize = 2048;

#[derive(Default)]
struct KnownUploads {
    entries: HashMap<ContentKey, (String, DateTime<Utc>)>,
    order: VecDeque<ContentKey>,
}

impl KnownUploads {
    fn get(&self, key: &ContentKey) -> Option<&(String, DateTime<Utc>)> {
        self.entries.get(key)
    }

    fn insert(
        &mut self,
        key: ContentKey,
        id: String,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) {
        if self.entries.insert(key, (id, expires_at)).is_some() {
            self.order.retain(|k| k != &key);
            self.order.push_back(key);
            return;
        }
        self.order.push_back(key);
        if self.entries.len() > MAX_KNOWN_UPLOADS {
            self.entries.retain(|_, (_, exp)| *exp > now);
            while self.entries.len() > MAX_KNOWN_UPLOADS {
                if let Some(oldest) = self.order.pop_front() {
                    if oldest != key {
                        self.entries.remove(&oldest);
                    }
                } else {
                    break;
                }
            }
            self.order.retain(|k| self.entries.contains_key(k));
        }
    }

    fn retain_by_id(&mut self, ids: &[String]) {
        self.entries.retain(|_, (id, _)| !ids.contains(id));
        self.order.retain(|k| self.entries.contains_key(k));
    }

    fn prune_expired(&mut self, now: DateTime<Utc>) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, (_, expires_at)| *expires_at > now);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.order.retain(|k| self.entries.contains_key(k));
        }
        removed
    }
}

pub struct Uploads {
    db: Option<Db>,
    /// IDs already looked up or uploaded since the start, with when they expire, so most
    /// lookups don't need the database.
    known: Mutex<KnownUploads>,
}

impl Uploads {
    pub fn new(db: Option<Db>) -> Uploads {
        Uploads {
            db,
            known: Mutex::new(KnownUploads::default()),
        }
    }

    /// The ID of an earlier upload of the same content that's still good to use at `now`.
    pub async fn get(&self, key: ContentKey, now: DateTime<Utc>) -> Option<String> {
        let fresh = |expires_at: DateTime<Utc>| now + REUSE_MARGIN < expires_at;
        if let Some((id, expires_at)) = self.known.lock().unwrap().get(&key)
            && fresh(*expires_at)
        {
            return Some(id.clone());
        }
        let db = self.db.as_ref()?;
        let content = key.to_text();
        let found = db
            .read(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT file_id, expires_at FROM claude_uploads WHERE content = ?1",
                        [content],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .optional()?)
            })
            .await;
        let (id, expires_at) = match found {
            Ok(Some(row)) => row,
            Ok(None) => return None,
            Err(err) => {
                warn!("couldn't look up a Claude upload: {err:#}");
                return None;
            }
        };
        let expires_at = DateTime::from_timestamp(expires_at, 0)?;
        if !fresh(expires_at) {
            return None;
        }
        self.known
            .lock()
            .unwrap()
            .insert(key, id.clone(), expires_at, now);
        Some(id)
    }

    /// Remembers a new upload. A failed save is only logged: the upload still works, it
    /// just won't be found after a restart.
    pub async fn put(&self, key: ContentKey, id: &str, expires_at: DateTime<Utc>) {
        self.known
            .lock()
            .unwrap()
            .insert(key, id.to_string(), expires_at, Utc::now());
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let (content, id) = (key.to_text(), id.to_string());
        let saved = db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO claude_uploads (content, file_id, expires_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT (content) DO UPDATE
                     SET file_id = excluded.file_id, expires_at = excluded.expires_at",
                    params![content, id, expires_at.timestamp()],
                )?;
                Ok(())
            })
            .await;
        if let Err(err) = saved {
            warn!("couldn't save a Claude upload: {err:#}");
        }
    }

    /// Drops uploads Claude says are gone, so they're uploaded again.
    pub async fn forget(&self, ids: &[String]) {
        self.known.lock().unwrap().retain_by_id(ids);
        let Some(db) = self.db.as_ref() else {
            return;
        };
        if ids.is_empty() {
            return;
        }
        let ids = ids.to_vec();
        let deleted = db
            .call(move |conn| {
                let tx = conn.transaction()?;
                {
                    let mut stmt =
                        tx.prepare_cached("DELETE FROM claude_uploads WHERE file_id = ?1")?;
                    for id in &ids {
                        stmt.execute([id])?;
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await;
        if let Err(err) = deleted {
            warn!("couldn't drop a Claude upload: {err:#}");
        }
    }

    /// Evicts expired uploads from the in-memory cache and SQLite.
    pub async fn prune_expired(&self, now: DateTime<Utc>) -> usize {
        let mem_removed = self.known.lock().unwrap().prune_expired(now);
        let Some(db) = self.db.as_ref() else {
            return mem_removed;
        };
        let cutoff = now.timestamp();
        match db
            .call(move |conn| {
                Ok(conn.execute("DELETE FROM claude_uploads WHERE expires_at < ?1", [cutoff])?)
            })
            .await
        {
            Ok(deleted) => deleted,
            Err(err) => {
                warn!("couldn't prune expired Claude uploads: {err:#}");
                mem_removed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_ids_across_restarts_until_they_expire() {
        let db = Db::open_in_memory().await.unwrap();
        db.call(|conn| {
            crate::core::db::migrate(conn, "claude", MIGRATIONS)?;
            Ok(())
        })
        .await
        .unwrap();
        let now = Utc::now();
        let key = ContentKey::of(b"a picture");
        let uploads = Uploads::new(Some(db.clone()));
        assert_eq!(uploads.get(key, now).await, None);
        uploads.put(key, "file_1", now + TimeDelta::days(30)).await;
        assert_eq!(uploads.get(key, now).await.as_deref(), Some("file_1"));

        // After a restart it's found in the database.
        let restarted = Uploads::new(Some(db.clone()));
        assert_eq!(restarted.get(key, now).await.as_deref(), Some("file_1"));
        // Not in the last day before it expires.
        let late = now + TimeDelta::days(29) + TimeDelta::hours(1);
        assert_eq!(Uploads::new(Some(db.clone())).get(key, late).await, None);
        assert_eq!(restarted.get(key, late).await, None);

        // A new upload replaces it, and a gone one is forgotten everywhere.
        restarted
            .put(key, "file_2", late + TimeDelta::days(30))
            .await;
        assert_eq!(restarted.get(key, late).await.as_deref(), Some("file_2"));
        restarted.forget(&["file_2".to_string()]).await;
        assert_eq!(restarted.get(key, late).await, None);
        assert_eq!(Uploads::new(Some(db)).get(key, late).await, None);
    }

    #[tokio::test]
    async fn works_without_a_database() {
        let now = Utc::now();
        let key = ContentKey::of(b"a file");
        let uploads = Uploads::new(None);
        uploads.put(key, "file_1", now + TimeDelta::days(30)).await;
        assert_eq!(uploads.get(key, now).await.as_deref(), Some("file_1"));
        uploads.forget(&["file_1".to_string()]).await;
        assert_eq!(uploads.get(key, now).await, None);
    }

    #[tokio::test]
    async fn prune_expired_removes_db_and_memory_and_bounds_cache() {
        let db = Db::open_in_memory().await.unwrap();
        db.call(|conn| {
            crate::core::db::migrate(conn, "claude", MIGRATIONS)?;
            Ok(())
        })
        .await
        .unwrap();

        let now = Utc::now();
        let uploads = Uploads::new(Some(db.clone()));
        let expired_key = ContentKey::of(b"expired");
        let fresh_key = ContentKey::of(b"fresh");
        uploads
            .put(expired_key, "file_old", now - TimeDelta::hours(1))
            .await;
        uploads
            .put(fresh_key, "file_new", now + TimeDelta::days(10))
            .await;

        let pruned = uploads.prune_expired(now).await;
        assert_eq!(pruned, 1);
        assert!(uploads.known.lock().unwrap().get(&expired_key).is_none());
        assert!(uploads.known.lock().unwrap().get(&fresh_key).is_some());

        // DB row was removed too.
        let restarted = Uploads::new(Some(db));
        assert_eq!(
            restarted.get(expired_key, now - TimeDelta::days(5)).await,
            None
        );
        assert_eq!(
            restarted.get(fresh_key, now).await.as_deref(),
            Some("file_new")
        );

        // In-memory cache stays bounded at MAX_KNOWN_UPLOADS.
        let mem_only = Uploads::new(None);
        for i in 0..(MAX_KNOWN_UPLOADS + 50) {
            let key = ContentKey::of(&i.to_le_bytes());
            mem_only
                .put(key, &format!("f_{i}"), now + TimeDelta::days(10))
                .await;
        }
        assert!(mem_only.known.lock().unwrap().entries.len() <= MAX_KNOWN_UPLOADS);
    }
}
