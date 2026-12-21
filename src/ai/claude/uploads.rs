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
    // 4: canonical URL -> content key cache so unchanged attachments resolve to their
    // already-uploaded `file_id` without re-downloading Discord CDN URLs.
    "CREATE TABLE claude_url_cache (
        canonical_url TEXT PRIMARY KEY,
        content TEXT NOT NULL,
        mime TEXT NOT NULL,
        name TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS claude_url_cache_content ON claude_url_cache (content);",
];

/// Strips Discord's rotating signature parameters (`ex`, `is`, `hm`) while keeping the
/// canonical URL and all other query parameters intact.
pub fn canonicalize_url(raw: &str) -> String {
    let (without_frag, frag) = match raw.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (raw, None),
    };
    let Some((base, query)) = without_frag.split_once('?') else {
        return raw.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            !pair.is_empty()
                && !matches!(pair.split('=').next().unwrap_or(pair), "ex" | "is" | "hm")
        })
        .collect();
    let mut out = String::with_capacity(raw.len());
    out.push_str(base);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Cached metadata for a URL mapped to a Claude content upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlCacheEntry {
    pub key: ContentKey,
    pub mime: String,
    pub name: String,
}

/// Maximum number of canonical URL entries retained in memory.
const MAX_KNOWN_URLS: usize = 2048;

#[derive(Default)]
struct KnownUrlCache {
    entries: HashMap<String, UrlCacheEntry>,
    order: VecDeque<String>,
}

impl KnownUrlCache {
    fn get(&self, canonical_url: &str) -> Option<&UrlCacheEntry> {
        self.entries.get(canonical_url)
    }

    fn insert(&mut self, canonical_url: String, entry: UrlCacheEntry) {
        if self.entries.insert(canonical_url.clone(), entry).is_some() {
            self.order.retain(|u| u != &canonical_url);
            self.order.push_back(canonical_url);
            return;
        }
        self.order.push_back(canonical_url.clone());
        while self.entries.len() > MAX_KNOWN_URLS {
            if let Some(oldest) = self.order.pop_front() {
                if oldest != canonical_url {
                    self.entries.remove(&oldest);
                }
            } else {
                break;
            }
        }
        self.order.retain(|u| self.entries.contains_key(u));
    }

    fn remove(&mut self, canonical_url: &str) {
        if self.entries.remove(canonical_url).is_some() {
            self.order.retain(|u| u != canonical_url);
        }
    }

    fn remove_by_keys(&mut self, keys: &[ContentKey]) {
        if keys.is_empty() {
            return;
        }
        self.entries.retain(|_, entry| !keys.contains(&entry.key));
        self.order.retain(|u| self.entries.contains_key(u));
    }

    fn rename_by_key(&mut self, key: ContentKey, name: &str) {
        for entry in self.entries.values_mut() {
            if entry.key == key {
                entry.name = name.to_string();
            }
        }
    }
}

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

    fn remove_by_ids(&mut self, ids: &[String]) -> Vec<ContentKey> {
        let removed: Vec<ContentKey> = self
            .entries
            .iter()
            .filter_map(|(k, (id, _))| ids.contains(id).then_some(*k))
            .collect();
        if !removed.is_empty() {
            for key in &removed {
                self.entries.remove(key);
            }
            self.order.retain(|k| self.entries.contains_key(k));
        }
        removed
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
    /// Canonical URL -> `ContentKey` + media metadata, bounded in memory and backed by
    /// `claude_url_cache`.
    known_urls: Mutex<KnownUrlCache>,
}

impl Uploads {
    pub fn new(db: Option<Db>) -> Uploads {
        Uploads {
            db,
            known: Mutex::new(KnownUploads::default()),
            known_urls: Mutex::new(KnownUrlCache::default()),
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

    /// Looks up a previously cached URL if its underlying `file_id` in `claude_uploads` is
    /// still valid at `now`.
    pub async fn get_url(&self, raw_url: &str, now: DateTime<Utc>) -> Option<UrlCacheEntry> {
        let canon = canonicalize_url(raw_url);
        let cached = self.known_urls.lock().unwrap().get(&canon).cloned();
        if let Some(entry) = cached {
            if self.get(entry.key, now).await.is_some() {
                return Some(entry);
            }
            self.known_urls.lock().unwrap().remove(&canon);
            return None;
        }
        let db = self.db.as_ref()?;
        let canon_for_db = canon.clone();
        let found = db
            .read(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT content, mime, name FROM claude_url_cache WHERE canonical_url = ?1",
                        [canon_for_db],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        },
                    )
                    .optional()?)
            })
            .await;
        let (content, mime, name) = match found {
            Ok(Some(row)) => row,
            Ok(None) => return None,
            Err(err) => {
                warn!("couldn't look up a Claude URL cache entry: {err:#}");
                return None;
            }
        };
        let key = ContentKey::from_text(&content)?;
        self.get(key, now).await.as_ref()?;
        let entry = UrlCacheEntry { key, mime, name };
        self.known_urls.lock().unwrap().insert(canon, entry.clone());
        Some(entry)
    }

    /// Associates `raw_url` (by canonical URL) with an uploaded `key`, `mime`, and `name`.
    pub async fn put_url(&self, raw_url: &str, key: ContentKey, mime: &str, name: &str) {
        let canon = canonicalize_url(raw_url);
        let entry = UrlCacheEntry {
            key,
            mime: mime.to_string(),
            name: name.to_string(),
        };
        self.known_urls.lock().unwrap().insert(canon.clone(), entry);
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let (content, mime, name, updated_at) = (
            key.to_text(),
            mime.to_string(),
            name.to_string(),
            Utc::now().timestamp(),
        );
        let saved = db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO claude_url_cache (canonical_url, content, mime, name, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (canonical_url) DO UPDATE SET
                         content = excluded.content,
                         mime = excluded.mime,
                         name = excluded.name,
                         updated_at = excluded.updated_at",
                    params![canon, content, mime, name, updated_at],
                )?;
                Ok(())
            })
            .await;
        if let Err(err) = saved {
            warn!("couldn't save a Claude URL cache entry: {err:#}");
        }
    }

    /// Updates the cached container/attachment name for all URL entries mapped to `key`
    /// (for example when an oversized image is shrunk and uploaded as `.jpeg`).
    pub async fn rename_url_for_key(&self, key: ContentKey, name: &str) {
        self.known_urls.lock().unwrap().rename_by_key(key, name);
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let content = key.to_text();
        let name = name.to_string();
        let updated = db
            .call(move |conn| {
                conn.execute(
                    "UPDATE claude_url_cache SET name = ?1 WHERE content = ?2",
                    params![name, content],
                )?;
                Ok(())
            })
            .await;
        if let Err(err) = updated {
            warn!("couldn't rename Claude URL cache entry: {err:#}");
        }
    }

    /// Drops uploads Claude says are gone, so they're uploaded again. Also drops any URL
    /// cache entries pointing to those uploads.
    pub async fn forget(&self, ids: &[String]) {
        let mem_dropped = self.known.lock().unwrap().remove_by_ids(ids);
        self.known_urls.lock().unwrap().remove_by_keys(&mem_dropped);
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
                let mut dropped_keys = Vec::new();
                {
                    let mut select =
                        tx.prepare_cached("SELECT content FROM claude_uploads WHERE file_id = ?1")?;
                    let mut del_urls =
                        tx.prepare_cached("DELETE FROM claude_url_cache WHERE content = ?1")?;
                    let mut del_uploads =
                        tx.prepare_cached("DELETE FROM claude_uploads WHERE file_id = ?1")?;
                    for id in &ids {
                        let contents: Vec<String> = select
                            .query_map([id], |row| row.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        for content in contents {
                            del_urls.execute([&content])?;
                            if let Some(key) = ContentKey::from_text(&content) {
                                dropped_keys.push(key);
                            }
                        }
                        del_uploads.execute([id])?;
                    }
                }
                tx.commit()?;
                Ok(dropped_keys)
            })
            .await;
        match deleted {
            Ok(dropped_keys) => {
                self.known_urls
                    .lock()
                    .unwrap()
                    .remove_by_keys(&dropped_keys);
            }
            Err(err) => warn!("couldn't drop a Claude upload: {err:#}"),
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

    #[tokio::test]
    async fn url_cache_strips_discord_signatures_persists_and_cleans_up_on_forget() {
        assert_eq!(
            canonicalize_url(
                "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=6789abcd&is=67880000&hm=deadbeef"
            ),
            "https://cdn.discordapp.com/attachments/1/2/cat.png"
        );
        assert_eq!(
            canonicalize_url(
                "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=1&format=webp&is=2&width=800&hm=3"
            ),
            "https://cdn.discordapp.com/attachments/1/2/cat.png?format=webp&width=800"
        );

        let db = Db::open_in_memory().await.unwrap();
        db.call(|conn| {
            crate::core::db::migrate(conn, "claude", MIGRATIONS)?;
            Ok(())
        })
        .await
        .unwrap();

        let now = Utc::now();
        let key = ContentKey::of(b"cached image bytes");
        let uploads = Uploads::new(Some(db.clone()));
        uploads
            .put(key, "file_url_1", now + TimeDelta::days(30))
            .await;
        uploads
            .put_url(
                "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=aaaa&is=bbbb&hm=cccc",
                key,
                "image/png",
                "cat.png",
            )
            .await;

        // A refreshed Discord URL with new ex/is/hm hits the same canonical entry.
        let hit = uploads
            .get_url(
                "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=dddd&is=eeee&hm=ffff",
                now,
            )
            .await
            .expect("URL cache hit");
        assert_eq!(hit.key, key);
        assert_eq!(hit.mime, "image/png");
        assert_eq!(hit.name, "cat.png");

        // After restart (cold memory), SQLite backs the URL cache too.
        let restarted = Uploads::new(Some(db.clone()));
        let restarted_hit = restarted
            .get_url(
                "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=9999&is=8888&hm=7777",
                now,
            )
            .await
            .expect("persisted URL cache hit");
        assert_eq!(restarted_hit.key, key);

        // Forgetting the underlying file_id invalidates both memory and SQLite URL cache.
        restarted.forget(&["file_url_1".to_string()]).await;
        assert_eq!(
            restarted
                .get_url(
                    "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=9999&is=8888&hm=7777",
                    now,
                )
                .await,
            None
        );
        assert_eq!(
            Uploads::new(Some(db))
                .get_url("https://cdn.discordapp.com/attachments/1/2/cat.png", now)
                .await,
            None
        );

        // In-memory URL cache stays bounded at MAX_KNOWN_URLS.
        let mem_only = Uploads::new(None);
        for i in 0..(MAX_KNOWN_URLS + 50) {
            let k = ContentKey::of(&i.to_le_bytes());
            mem_only
                .put_url(
                    &format!("https://example.com/{i}.png"),
                    k,
                    "image/png",
                    "p.png",
                )
                .await;
        }
        assert!(mem_only.known_urls.lock().unwrap().entries.len() <= MAX_KNOWN_URLS);
    }
}
