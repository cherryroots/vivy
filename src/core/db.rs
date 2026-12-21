//! The SQLite database: one file, opened once, shared by every feature.
//!
//! `rusqlite` is a blocking library. `tokio-rusqlite` runs it on its own thread, and
//! [`Db::call`] sends a closure to that thread for writes/transactions while [`Db::read`]
//! dispatches read-only closures across a pool of WAL read-only connections. The closure
//! gets a plain `&mut rusqlite::Connection`, so the SQL code is ordinary synchronous Rust:
//!
//! ```ignore
//! let count = ctx.db.read(|conn| {
//!     Ok(conn.query_row("SELECT count(*) FROM reminders", [], |row| row.get(0))?)
//! }).await?;
//! ```

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure};
use rusqlite::{Connection, OpenFlags};

pub const READ_POOL_SIZE: usize = 3;
pub const SLOW_QUERY_THRESHOLD: Duration = Duration::from_millis(100);
const LATENCY_RING_CAP: usize = 256;
const DBSTAT_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Default)]
pub struct DbStats {
    pub reads: AtomicU64,
    pub writes: AtomicU64,
    pub slow_queries: AtomicU64,
    latencies_us: std::sync::Mutex<VecDeque<u32>>,
}

impl DbStats {
    fn record(&self, elapsed: Duration, is_write: bool) {
        if is_write {
            self.writes.fetch_add(1, Ordering::Relaxed);
        } else {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        if elapsed > SLOW_QUERY_THRESHOLD {
            self.slow_queries.fetch_add(1, Ordering::Relaxed);
        }
        let us = elapsed.as_micros().min(u32::MAX as u128) as u32;
        let mut ring = self.latencies_us.lock().unwrap_or_else(|e| e.into_inner());
        if ring.len() >= LATENCY_RING_CAP {
            ring.pop_front();
        }
        ring.push_back(us);
    }

    pub fn snapshot(&self) -> DbLatencySummary {
        let mut samples: Vec<u32> = {
            let ring = self.latencies_us.lock().unwrap_or_else(|e| e.into_inner());
            ring.iter().copied().collect()
        };
        let sample_count = samples.len();
        let (p50_us, p95_us, max_us) = if samples.is_empty() {
            (0, 0, 0)
        } else {
            samples.sort_unstable();
            let p50 = samples[(sample_count - 1) * 50 / 100];
            let p95 = samples[(sample_count - 1) * 95 / 100];
            let max = *samples.last().unwrap();
            (p50, p95, max)
        };
        DbLatencySummary {
            reads: self.reads.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            slow_queries: self.slow_queries.load(Ordering::Relaxed),
            p50_us,
            p95_us,
            max_us,
            sample_count,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DbLatencySummary {
    pub reads: u64,
    pub writes: u64,
    pub slow_queries: u64,
    pub p50_us: u32,
    pub p95_us: u32,
    pub max_us: u32,
    pub sample_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableFootprint {
    pub name: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct DbHealth {
    pub main_bytes: u64,
    pub wal_bytes: u64,
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    pub freelist_bytes: u64,
    pub auto_vacuum: u64, // 0 = NONE, 1 = FULL, 2 = INCREMENTAL
    pub journal_mode: String,
    pub latency: DbLatencySummary,
    pub top_tables: Vec<TableFootprint>,
}

#[derive(Debug, Clone, Default)]
pub struct MaintenanceReport {
    pub wal_busy: i64,
    pub wal_log_pages: i64,
    pub wal_checkpointed_pages: i64,
    pub optimized: bool,
    pub vacuumed_incremental: bool,
}

#[derive(Debug, Clone)]
pub struct CompactionReport {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub before_page_size: u64,
    pub after_page_size: u64,
    pub before_pages: u64,
    pub after_pages: u64,
    pub before_freelist: u64,
    pub after_freelist: u64,
    pub auto_vacuum: u64,
}

type DbStatCache = tokio::sync::Mutex<Option<(Instant, Vec<TableFootprint>)>>;

#[derive(Clone)]
pub struct Db {
    writer: tokio_rusqlite::Connection,
    readers: Arc<[tokio_rusqlite::Connection]>,
    next_reader: Arc<AtomicUsize>,
    stats: Arc<DbStats>,
    db_path: Option<PathBuf>,
    dbstat_cache: Arc<DbStatCache>,
}

impl Db {
    pub async fn open(path: &str) -> anyhow::Result<Db> {
        if path == ":memory:" {
            return Self::open_in_memory().await;
        }
        // Open and configure the RW writer connection first so first-time creation and
        // DELETE -> WAL transitions complete before read-only pool connections attach.
        let writer = tokio_rusqlite::Connection::open(path).await?;
        map_call_err(writer.call(configure).await)?;

        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut readers = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let reader = tokio_rusqlite::Connection::open_with_flags(path, flags).await?;
            map_call_err(reader.call(configure_reader).await)?;
            readers.push(reader);
        }

        Ok(Db {
            writer,
            readers: Arc::from(readers),
            next_reader: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(DbStats::default()),
            db_path: Some(PathBuf::from(path)),
            dbstat_cache: Arc::new(tokio::sync::Mutex::new(None)),
        })
    }

    pub async fn open_in_memory() -> anyhow::Result<Db> {
        let writer = tokio_rusqlite::Connection::open_in_memory().await?;
        map_call_err(writer.call(configure).await)?;
        Ok(Db {
            writer,
            readers: Arc::from([]),
            next_reader: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(DbStats::default()),
            db_path: None,
            dbstat_cache: Arc::new(tokio::sync::Mutex::new(None)),
        })
    }

    /// Runs a read-only closure `f` on a pooled WAL reader connection (falling back to the
    /// writer connection for in-memory databases).
    pub async fn read<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = if self.readers.is_empty() {
            &self.writer
        } else {
            let idx = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
            &self.readers[idx]
        };
        let started = Instant::now();
        let res = run_protected(conn, f).await;
        self.stats.record(started.elapsed(), false);
        res
    }

    /// Runs `f` on the writer database thread and returns its result.
    pub async fn call<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let started = Instant::now();
        let res = run_protected(&self.writer, f).await;
        self.stats.record(started.elapsed(), true);
        res
    }

    pub fn stats_snapshot(&self) -> DbLatencySummary {
        self.stats.snapshot()
    }

    pub fn path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Runs routine WAL maintenance: passive checkpoint, bounded incremental vacuum (if
    /// `auto_vacuum = INCREMENTAL`), and optionally `PRAGMA optimize`.
    pub async fn maintain(&self, run_optimize: bool) -> anyhow::Result<MaintenanceReport> {
        self.call(move |conn| {
            let (wal_busy, wal_log_pages, wal_checkpointed_pages): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            let auto_vacuum: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
            let vacuumed_incremental = if auto_vacuum == 2 {
                conn.execute_batch("PRAGMA incremental_vacuum(512);")?;
                true
            } else {
                false
            };
            let optimized = if run_optimize {
                conn.execute_batch("PRAGMA optimize;")?;
                true
            } else {
                false
            };
            Ok(MaintenanceReport {
                wal_busy,
                wal_log_pages,
                wal_checkpointed_pages,
                optimized,
                vacuumed_incremental,
            })
        })
        .await
    }

    /// Runs an aggressive online maintenance pass: truncating WAL checkpoint, full
    /// incremental vacuum (when `auto_vacuum == 2`), and `PRAGMA optimize`.
    pub async fn checkpoint_and_vacuum_online(&self) -> anyhow::Result<MaintenanceReport> {
        self.call(|conn| {
            let (wal_busy, wal_log_pages, wal_checkpointed_pages): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            let auto_vacuum: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
            let vacuumed_incremental = if auto_vacuum == 2 {
                conn.execute_batch("PRAGMA incremental_vacuum;")?;
                true
            } else {
                false
            };
            conn.execute_batch("PRAGMA optimize;")?;
            Ok(MaintenanceReport {
                wal_busy,
                wal_log_pages,
                wal_checkpointed_pages,
                optimized: true,
                vacuumed_incremental,
            })
        })
        .await
    }

    /// Exclusively compacts an offline SQLite database file, migrating it to `page_size = 16384`,
    /// `auto_vacuum = INCREMENTAL`, and `VACUUM`, then restoring `WAL` mode.
    pub fn compact_offline(path: &Path) -> anyhow::Result<CompactionReport> {
        ensure!(
            path.exists(),
            "database file does not exist: {}",
            path.display()
        );
        let before_bytes = db_and_wal_bytes(path)?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");

        let before_page_size: u64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
        let before_pages: u64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
        let before_freelist: u64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;

        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;
             PRAGMA page_size = 16384;
             PRAGMA auto_vacuum = INCREMENTAL;
             VACUUM;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA optimize;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )?;

        let after_page_size: u64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
        let after_pages: u64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
        let after_freelist: u64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
        let auto_vacuum: u64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;

        ensure!(
            after_page_size == 16384,
            "expected page_size=16384 after compaction, got {after_page_size}"
        );
        ensure!(
            auto_vacuum == 2,
            "expected auto_vacuum=2 after compaction, got {auto_vacuum}"
        );
        ensure!(
            after_freelist == 0,
            "expected freelist_count=0 after compaction, got {after_freelist}"
        );

        conn.close().map_err(|(_, err)| err)?;
        let after_bytes = db_and_wal_bytes(path)?;

        Ok(CompactionReport {
            before_bytes,
            after_bytes,
            before_page_size,
            after_page_size,
            before_pages,
            after_pages,
            before_freelist,
            after_freelist,
            auto_vacuum,
        })
    }

    /// Runs `PRAGMA optimize` and `PRAGMA wal_checkpoint(TRUNCATE)` on the writer during
    /// graceful shutdown.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.call(|conn| {
            conn.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
        .await
    }

    /// Deterministically closes all pooled reader connections and the writer connection,
    /// waiting until SQLite finishes closing every underlying handle.
    pub async fn close(self) -> anyhow::Result<()> {
        for reader in self.readers.iter().cloned() {
            reader
                .close()
                .await
                .map_err(|err| anyhow!("closing reader connection: {err}"))?;
        }
        self.writer
            .close()
            .await
            .map_err(|err| anyhow!("closing writer connection: {err}"))?;
        Ok(())
    }

    /// Collects database file sizes, page/freelist stats, latency summary, and cached top-5
    /// table footprints (15-minute cache on `dbstat`).
    pub async fn health_snapshot(&self, db_path: Option<&Path>) -> anyhow::Result<DbHealth> {
        let (main_bytes, wal_bytes) = match db_path {
            Some(path) => {
                let main = tokio::fs::metadata(path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                let wal = tokio::fs::metadata(wal_path_for(path))
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                (main, wal)
            }
            None => (0, 0),
        };

        let (page_size, page_count, freelist_count, auto_vacuum, journal_mode) = self
            .read(|conn| {
                let page_size: u64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
                let page_count: u64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
                let freelist_count: u64 =
                    conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
                let auto_vacuum: u64 =
                    conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
                let journal_mode: String =
                    conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
                Ok((
                    page_size,
                    page_count,
                    freelist_count,
                    auto_vacuum,
                    journal_mode,
                ))
            })
            .await?;

        let top_tables = {
            let mut cache = self.dbstat_cache.lock().await;
            let cached = cache
                .as_ref()
                .filter(|(ts, _)| ts.elapsed() < DBSTAT_CACHE_TTL)
                .map(|(_, tables)| tables.clone());
            if let Some(tables) = cached {
                tables
            } else {
                let tables = self
                    .read(|conn| {
                        let res: rusqlite::Result<Vec<TableFootprint>> = (|| {
                            let mut stmt = conn.prepare(
                                "SELECT name, SUM(pgsize) AS sz FROM dbstat GROUP BY name ORDER BY sz DESC LIMIT 5",
                            )?;
                            let rows = stmt
                                .query_map([], |row| {
                                    Ok(TableFootprint {
                                        name: row.get(0)?,
                                        bytes: row.get::<_, i64>(1)?.max(0) as u64,
                                    })
                                })?
                                .collect::<rusqlite::Result<Vec<_>>>()?;
                            Ok(rows)
                        })();
                        Ok(res.unwrap_or_default())
                    })
                    .await
                    .unwrap_or_default();
                *cache = Some((Instant::now(), tables.clone()));
                tables
            }
        };

        let freelist_bytes = page_size.saturating_mul(freelist_count);
        let latency = self.stats_snapshot();

        Ok(DbHealth {
            main_bytes,
            wal_bytes,
            page_size,
            page_count,
            freelist_count,
            freelist_bytes,
            auto_vacuum,
            journal_mode,
            latency,
            top_tables,
        })
    }
}

async fn run_protected<T, F>(conn: &tokio_rusqlite::Connection, f: F) -> anyhow::Result<T>
where
    F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    // A panic would end the database thread for good, and every later call would fail
    // until a restart. Catch it here and turn it into a normal error instead.
    let f = move |conn: &mut Connection| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(conn)))
            .unwrap_or_else(|_| Err(anyhow!("the database code panicked")))
    };
    map_call_err(conn.call(f).await)
}

fn map_call_err<T>(
    res: std::result::Result<T, tokio_rusqlite::Error<anyhow::Error>>,
) -> anyhow::Result<T> {
    res.map_err(|err| match err {
        tokio_rusqlite::Error::Error(err) => err,
        _ => anyhow!("the database connection is closed"),
    })
}

fn wal_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn db_and_wal_bytes(path: &Path) -> anyhow::Result<u64> {
    let main = std::fs::metadata(path)?.len();
    let wal = match std::fs::metadata(wal_path_for(path)) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => return Err(err.into()),
    };
    Ok(main.saturating_add(wal))
}

/// Settings for the writer connection: busy timeout first so setting WAL waits instead of failing
/// immediately when another process holds a lock, WAL for concurrent reads, foreign keys so
/// `ON DELETE CASCADE` works, and tuned cache/mmap/autocheckpoint PRAGMAs.
pub fn configure(conn: &mut Connection) -> anyhow::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "cache_size", -64_000)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 134_217_728)?;
    conn.pragma_update(None, "wal_autocheckpoint", 1000)?;
    if conn.execute_batch("PRAGMA optimize = 0x10002;").is_err() {
        let _ = conn.execute_batch("PRAGMA optimize;");
    }
    Ok(())
}

/// Settings for pooled read-only connections.
pub fn configure_reader(conn: &mut Connection) -> anyhow::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "query_only", "ON")?;
    conn.pragma_update(None, "cache_size", -32_000)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 134_217_728)?;
    Ok(())
}

/// Brings one owner's tables up to date.
///
/// Every feature (and the core) owns a list of SQL migrations. Migration `n` in the list is
/// version `n + 1`. The `schema_migrations` table remembers the highest version that ran
/// for each owner, so only new migrations run. Never edit a migration that has shipped:
/// add a new one to the end of the list instead.
///
/// Returns how many migrations ran.
pub fn migrate(conn: &mut Connection, owner: &str, migrations: &[&str]) -> anyhow::Result<usize> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            owner TEXT NOT NULL,
            version INTEGER NOT NULL,
            applied_at INTEGER NOT NULL,
            PRIMARY KEY (owner, version)
        )",
    )?;
    let current: usize = conn.query_row(
        "SELECT coalesce(max(version), 0) FROM schema_migrations WHERE owner = ?1",
        [owner],
        |row| row.get(0),
    )?;

    let mut ran = 0;
    for (index, sql) in migrations.iter().enumerate().skip(current) {
        let version = index + 1;
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .map_err(|err| anyhow!("{owner} migration {version} failed: {err}"))?;
        tx.execute(
            "INSERT INTO schema_migrations (owner, version, applied_at) VALUES (?1, ?2, unixepoch())",
            (owner, version),
        )?;
        tx.commit()?;
        ran += 1;
    }
    Ok(ran)
}

/// Tables that belong to the core rather than to one feature.
pub const CORE_MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE user_settings (
        user_id INTEGER PRIMARY KEY,
        timezone TEXT
    );
    CREATE TABLE legacy_imports (
        part TEXT PRIMARY KEY,
        imported_at INTEGER NOT NULL,
        rows INTEGER NOT NULL
    );",
    // 2: what the AI costs per calendar month (UTC), see `ai::Spend`. `warned` is the
    // highest share of the budget already warned about, in percent.
    "CREATE TABLE ai_spend (
        month TEXT NOT NULL,
        provider TEXT NOT NULL,
        usd REAL NOT NULL,
        warned INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (month, provider)
    );",
    // 3: the estimate and input tokens per job ("chat", "diary", ...), for the status
    // message's cost per job and cache hit rate.
    "CREATE TABLE ai_spend_jobs (
        month TEXT NOT NULL,
        provider TEXT NOT NULL,
        job TEXT NOT NULL,
        usd REAL NOT NULL,
        input INTEGER NOT NULL,
        cache_read INTEGER NOT NULL,
        cache_write INTEGER NOT NULL,
        PRIMARY KEY (month, provider, job)
    );",
    // 4: settings for the whole bot, like owner mode (see `core::settings`).
    "CREATE TABLE bot_settings (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );",
    // 5: the one-time import from voltgpt's database is gone, and with it the table that
    // recorded which parts were done.
    "DROP TABLE legacy_imports;",
];

/// An in-memory database with the core tables and the given migrations, for tests.
#[cfg(test)]
pub fn test_connection(owner: &str, migrations: &[&str]) -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    configure(&mut conn).unwrap();
    migrate(&mut conn, "core", CORE_MIGRATIONS).unwrap();
    migrate(&mut conn, owner, migrations).unwrap();
    if owner == "snails" {
        crate::features::snails::store::migrate_picture_crops(&mut conn).unwrap();
    }
    conn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_run_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        let v1 = ["CREATE TABLE a (x INTEGER)"];
        assert_eq!(migrate(&mut conn, "test", &v1).unwrap(), 1);
        assert_eq!(migrate(&mut conn, "test", &v1).unwrap(), 0);

        let v2 = [
            "CREATE TABLE a (x INTEGER)",
            "ALTER TABLE a ADD COLUMN y INTEGER",
        ];
        assert_eq!(migrate(&mut conn, "test", &v2).unwrap(), 1);
        conn.execute("INSERT INTO a (x, y) VALUES (1, 2)", [])
            .unwrap();

        // Owners are tracked separately.
        assert_eq!(
            migrate(&mut conn, "other", &["CREATE TABLE b (x)"]).unwrap(),
            1
        );
    }

    #[test]
    fn failed_migration_rolls_back() {
        let mut conn = Connection::open_in_memory().unwrap();
        let bad = ["CREATE TABLE a (x); NOT SQL"];
        assert!(migrate(&mut conn, "test", &bad).is_err());
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[tokio::test]
    async fn call_returns_errors() {
        let db = Db::open_in_memory().await.unwrap();
        let err = db
            .call(|conn| Ok(conn.execute("SELECT * FROM missing", [])?))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn configure_sets_busy_timeout_and_foreign_keys() {
        let mut conn = Connection::open_in_memory().unwrap();
        configure(&mut conn).unwrap();
        let timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        let fk: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        let cache_size: i64 = conn
            .pragma_query_value(None, "cache_size", |r| r.get(0))
            .unwrap();
        let wal_autocheckpoint: i64 = conn
            .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
        assert_eq!(fk, 1);
        assert_eq!(cache_size, -64_000);
        assert_eq!(wal_autocheckpoint, 1000);
    }

    #[tokio::test]
    async fn read_pool_round_robin_enforces_read_only_and_in_memory_fallback() {
        // In-memory DB has no separate reader pool and falls back to writer while still
        // counting reads in DbStats.
        let mem_db = Db::open_in_memory().await.unwrap();
        assert!(mem_db.path().is_none());
        assert!(mem_db.readers.is_empty());
        mem_db
            .call(|conn| {
                conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, val TEXT)", [])?;
                conn.execute("INSERT INTO items (id, val) VALUES (1, 'hello')", [])?;
                Ok(())
            })
            .await
            .unwrap();
        let val: String = mem_db
            .read(
                |conn| Ok(conn.query_row("SELECT val FROM items WHERE id = 1", [], |r| r.get(0))?),
            )
            .await
            .unwrap();
        assert_eq!(val, "hello");
        let mem_stats = mem_db.stats_snapshot();
        assert_eq!(mem_stats.writes, 1);
        assert_eq!(mem_stats.reads, 1);

        // File DB opens READ_POOL_SIZE read-only connections and round-robins across them.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pool.db");
        let db = Db::open(path.to_str().unwrap()).await.unwrap();
        assert_eq!(db.path(), Some(path.as_path()));
        assert_eq!(db.readers.len(), READ_POOL_SIZE);

        db.call(|conn| {
            conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, val TEXT)", [])?;
            conn.execute("INSERT INTO items (id, val) VALUES (1, 'wal-ok')", [])?;
            Ok(())
        })
        .await
        .unwrap();

        // Attempting a write inside `Db::read` on a file DB must fail (query_only / RO).
        let write_err = db
            .read(|conn| {
                conn.execute("INSERT INTO items (id, val) VALUES (2, 'bad')", [])?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            write_err.to_string().to_lowercase().contains("read-only")
                || write_err.to_string().to_lowercase().contains("readonly"),
            "expected read-only error, got: {write_err}"
        );

        // Consecutive reads distribute across distinct reader threads/handles.
        let mut thread_ids = std::collections::HashSet::new();
        for _ in 0..READ_POOL_SIZE {
            let (val, tid) = db
                .read(|conn| {
                    let v: String =
                        conn.query_row("SELECT val FROM items WHERE id = 1", [], |r| r.get(0))?;
                    Ok((v, std::thread::current().id()))
                })
                .await
                .unwrap();
            assert_eq!(val, "wal-ok");
            thread_ids.insert(tid);
        }
        assert_eq!(thread_ids.len(), READ_POOL_SIZE);
        db.close().await.unwrap();
        mem_db.close().await.unwrap();
    }

    #[tokio::test]
    async fn catch_unwind_and_db_stats_record_latencies_and_slow_queries() {
        let db = Db::open_in_memory().await.unwrap();

        // Panic in `read` and `call` are caught without poisoning the DB threads.
        let read_panic = db
            .read::<(), _>(|_| panic!("boom in read"))
            .await
            .unwrap_err();
        assert!(read_panic.to_string().contains("panicked"));

        let call_panic = db
            .call::<(), _>(|_| panic!("boom in call"))
            .await
            .unwrap_err();
        assert!(call_panic.to_string().contains("panicked"));

        // Slow query (>100ms) increments `slow_queries`.
        db.read(|_| {
            std::thread::sleep(Duration::from_millis(120));
            Ok(())
        })
        .await
        .unwrap();

        let snap = db.stats_snapshot();
        assert_eq!(snap.reads, 2);
        assert_eq!(snap.writes, 1);
        assert_eq!(snap.slow_queries, 1);
        assert_eq!(snap.sample_count, 3);
        assert!(snap.p50_us <= snap.p95_us && snap.p95_us <= snap.max_us);
        assert!(snap.max_us >= 100_000);

        // Ring buffer stays bounded at LATENCY_RING_CAP = 256.
        let stats = DbStats::default();
        for i in 0..300u64 {
            stats.record(Duration::from_micros(i * 10), i % 2 == 0);
        }
        let bounded = stats.snapshot();
        assert_eq!(bounded.writes, 150);
        assert_eq!(bounded.reads, 150);
        assert_eq!(bounded.sample_count, LATENCY_RING_CAP);
        assert_eq!(bounded.max_us, 2990);
    }

    #[tokio::test]
    async fn compact_offline_fails_fast_and_migrates_page_size_and_auto_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.db");
        let err = Db::compact_offline(&missing).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");

        // Create a populated WAL database with default page_size/auto_vacuum=0 and freelist pages.
        let db_path = dir.path().join("compact.db");
        {
            let db = Db::open(db_path.to_str().unwrap()).await.unwrap();
            db.call(|conn| {
                conn.execute(
                    "CREATE TABLE payload (id INTEGER PRIMARY KEY, body TEXT NOT NULL)",
                    [],
                )?;
                let big = "x".repeat(4000);
                for i in 0..80 {
                    conn.execute("INSERT INTO payload (id, body) VALUES (?1, ?2)", (i, &big))?;
                }
                conn.execute("DELETE FROM payload WHERE id % 2 = 0", [])?;
                Ok(())
            })
            .await
            .unwrap();
            db.shutdown().await.unwrap();
            db.close().await.unwrap();
        }

        let report = Db::compact_offline(&db_path).unwrap();
        assert_eq!(report.after_page_size, 16384);
        assert_eq!(report.auto_vacuum, 2);
        assert_eq!(report.after_freelist, 0);
        assert!(report.after_pages > 0);
        assert!(report.after_bytes > 0);

        // Re-open with `Db::open` and verify 100% row parity + online incremental maintenance.
        let reopened = Db::open(db_path.to_str().unwrap()).await.unwrap();
        let count: i64 = reopened
            .read(|conn| Ok(conn.query_row("SELECT count(*) FROM payload", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 40);

        // Delete more rows to create freelist pages, then run `maintain` & `checkpoint_and_vacuum_online`.
        reopened
            .call(|conn| {
                conn.execute("DELETE FROM payload WHERE id < 40", [])?;
                Ok(())
            })
            .await
            .unwrap();
        let m_report = reopened.maintain(false).await.unwrap();
        assert!(m_report.vacuumed_incremental);
        assert!(!m_report.optimized);

        let v_report = reopened.checkpoint_and_vacuum_online().await.unwrap();
        assert!(v_report.vacuumed_incremental);
        assert!(v_report.optimized);
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn health_snapshot_and_shutdown_report_sizes_and_cache_dbstat() {
        // In-memory health snapshot succeeds cleanly with zero file sizes.
        let mem_db = Db::open_in_memory().await.unwrap();
        let mem_health = mem_db.health_snapshot(None).await.unwrap();
        assert_eq!(mem_health.main_bytes, 0);
        assert_eq!(mem_health.wal_bytes, 0);
        assert!(mem_health.page_size > 0);

        // File DB health snapshot reports sizes, mode, and caches `dbstat` top tables.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("health.db");
        let db = Db::open(db_path.to_str().unwrap()).await.unwrap();
        db.call(|conn| {
            conn.execute("CREATE TABLE t1 (id INTEGER PRIMARY KEY, body TEXT)", [])?;
            conn.execute("INSERT INTO t1 (id, body) VALUES (1, 'abc')", [])?;
            Ok(())
        })
        .await
        .unwrap();

        let h1 = db.health_snapshot(db.path()).await.unwrap();
        assert_eq!(h1.journal_mode.to_lowercase(), "wal");
        assert!(h1.main_bytes > 0);
        assert_eq!(h1.freelist_bytes, h1.page_size * h1.freelist_count);
        let reads_after_first = h1.latency.reads;

        // Second immediate call hits the 15-min dbstat cache (only 1 read for PRAGMAs, not 2).
        let h2 = db.health_snapshot(db.path()).await.unwrap();
        assert_eq!(h2.latency.reads, reads_after_first + 1);
        assert_eq!(h2.top_tables, h1.top_tables);

        db.shutdown().await.unwrap();
        db.close().await.unwrap();
        mem_db.close().await.unwrap();
    }
}
