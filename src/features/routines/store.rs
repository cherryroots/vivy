//! The routines tables and every query on them. Plain synchronous `rusqlite`; async code
//! runs these through `ctx.db.call(...)`, and unit tests run on an in-memory database.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE routines_tasks (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        guild_id INTEGER,                            -- NULL in DMs
        channel_id INTEGER NOT NULL,
        user_id INTEGER NOT NULL,
        prompt TEXT NOT NULL,
        only_if_triggered INTEGER NOT NULL DEFAULT 0,
        schedule_text TEXT NOT NULL,
        repeat_rule TEXT,                            -- serialized schedule::describe_repeat; NULL for one-off
        tz TEXT NOT NULL,                            -- IANA timezone name
        next_run_at INTEGER NOT NULL,                -- unix seconds
        last_run_at INTEGER,
        last_summary TEXT,
        run_count INTEGER NOT NULL DEFAULT 0,
        max_runs INTEGER,
        paused INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        consecutive_failures INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX routines_tasks_due ON routines_tasks (paused, next_run_at);
    CREATE INDEX routines_tasks_user ON routines_tasks (user_id, guild_id, next_run_at);
    CREATE INDEX routines_tasks_guild ON routines_tasks (guild_id, next_run_at);
    CREATE TABLE routines_runs (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        task_id INTEGER NOT NULL,
        scope TEXT NOT NULL,                         -- 'guild:<id>' or 'dm:<user_id>'
        ran_at INTEGER NOT NULL,
        notified INTEGER NOT NULL DEFAULT 0,
        summary TEXT,
        error TEXT
    );
    CREATE INDEX routines_runs_task ON routines_runs (task_id, ran_at);
    CREATE INDEX routines_runs_scope_day ON routines_runs (scope, ran_at);
    CREATE INDEX routines_runs_day ON routines_runs (ran_at);",
    // 2: optional zero-cost HTTP/RSS/Atom change watcher state per routine.
    "ALTER TABLE routines_tasks ADD COLUMN watch_url TEXT;
    ALTER TABLE routines_tasks ADD COLUMN watch_etag TEXT;
    ALTER TABLE routines_tasks ADD COLUMN watch_last_modified TEXT;
    ALTER TABLE routines_tasks ADD COLUMN watch_hash TEXT;
    ALTER TABLE routines_tasks ADD COLUMN watch_snippet TEXT;",
];

/// Persisted change-watcher metadata updated atomically when a watched URL is checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchUpdate {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub hash: Option<String>,
    pub snippet: Option<String>,
}

/// What's needed to create a scheduled routine.
#[derive(Debug, Clone)]
pub struct NewTask {
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub user_id: u64,
    pub prompt: String,
    pub only_if_triggered: bool,
    pub schedule_text: String,
    pub repeat_rule: Option<String>,
    pub tz: String,
    pub next_run_at: i64,
    pub max_runs: Option<u32>,
    pub created_at: i64,
    pub watch_url: Option<String>,
    pub watch_etag: Option<String>,
    pub watch_last_modified: Option<String>,
    pub watch_hash: Option<String>,
    pub watch_snippet: Option<String>,
}

/// Partial edit patch applied atomically inside a SQLite write transaction.
#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    pub prompt: Option<String>,
    pub only_if_triggered: Option<bool>,
    pub schedule: Option<SchedulePatch>,
    /// `None` keeps existing `max_runs`; `Some(None)` clears the limit; `Some(Some(n))` sets it.
    pub max_runs: Option<Option<u32>>,
    pub watch: WatchPatch,
}

/// Schedule fields updated together when `when` is provided to `edit_routine`.
#[derive(Debug, Clone)]
pub struct SchedulePatch {
    pub schedule_text: String,
    pub repeat_rule: Option<String>,
    pub tz: String,
    pub next_run_at: i64,
}

/// Watcher fields updated when `watch_url` is provided to `edit_routine`.
#[derive(Debug, Clone, Default)]
pub enum WatchPatch {
    #[default]
    Unchanged,
    Clear,
    Set {
        url: String,
        etag: Option<String>,
        last_modified: Option<String>,
        hash: Option<String>,
        snippet: Option<String>,
    },
}

/// Outcome of atomically applying a [`TaskPatch`] to an existing routine.
#[derive(Debug, Clone, PartialEq)]
pub enum PatchOutcome {
    Updated(Box<RoutineTask>),
    NotFound,
    MaxRunsTooLow { max: u32, run_count: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutineTask {
    pub id: i64,
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub user_id: u64,
    pub prompt: String,
    pub only_if_triggered: bool,
    pub schedule_text: String,
    pub repeat_rule: Option<String>,
    pub tz: String,
    pub next_run_at: i64,
    pub last_run_at: Option<i64>,
    pub last_summary: Option<String>,
    pub run_count: u32,
    pub max_runs: Option<u32>,
    pub paused: bool,
    pub created_at: i64,
    pub consecutive_failures: u32,
    pub watch_url: Option<String>,
    pub watch_etag: Option<String>,
    pub watch_last_modified: Option<String>,
    pub watch_hash: Option<String>,
    pub watch_snippet: Option<String>,
}

impl RoutineTask {
    /// Budget scope key: per-server in guilds, per-user in DMs.
    pub fn scope(&self) -> String {
        scope_key(self.guild_id, self.user_id)
    }
}

/// One recorded execution of a routine, kept for daily budget accounting and diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutineRun {
    pub id: i64,
    pub task_id: i64,
    pub scope: String,
    pub ran_at: i64,
    pub notified: bool,
    pub summary: Option<String>,
    pub error: Option<String>,
}

/// Stats for the control panel.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub active: usize,
    pub paused: usize,
    pub failing: usize,
    pub next_run_at: Option<i64>,
    pub runs_today: usize,
}

/// Stable budget scope key: `guild:<id>` in a server, `dm:<user_id>` in a DM.
pub fn scope_key(guild_id: Option<u64>, user_id: u64) -> String {
    match guild_id {
        Some(guild) => format!("guild:{guild}"),
        None => format!("dm:{user_id}"),
    }
}

/// Whether `user_id` (with `is_admin` from `config.toml`) may pause or cancel `task`.
/// In DMs (`guild_id == None`), only the creator is allowed (no admin override).
/// In servers, the creator or a bot admin is allowed.
pub fn can_manage(task: &RoutineTask, user_id: u64, is_admin: bool) -> bool {
    task.user_id == user_id || (task.guild_id.is_some() && is_admin)
}

/// Whether `user_id` may edit `task`'s prompt, schedule, or watcher (`edit_routine`).
/// In DMs, only the creator is allowed. In servers, only the creator or a bot owner is
/// allowed so a non-owner admin cannot edit a routine that executes as another user/owner.
pub fn can_edit(task: &RoutineTask, user_id: u64, is_owner: bool) -> bool {
    task.user_id == user_id || (task.guild_id.is_some() && is_owner)
}

/// Whether `user_id` may manually run or resume `task`.
/// In DMs, only the creator is allowed. In servers, a bot admin may trigger non-owner
/// routines, while owner-authored routines require a bot owner so a non-owner admin cannot
/// trigger owner-privileged execution.
pub fn can_trigger(
    task: &RoutineTask,
    user_id: u64,
    is_admin: bool,
    is_owner: bool,
    author_is_owner: bool,
) -> bool {
    if task.user_id == user_id {
        return true;
    }
    if task.guild_id.is_none() {
        return false;
    }
    if author_is_owner {
        is_owner
    } else {
        is_admin || is_owner
    }
}

/// Inserts a new routine and returns its ID.
pub fn add(conn: &Connection, new: &NewTask) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO routines_tasks (
            guild_id, channel_id, user_id, prompt, only_if_triggered,
            schedule_text, repeat_rule, tz, next_run_at, max_runs, created_at,
            watch_url, watch_etag, watch_last_modified, watch_hash, watch_snippet
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            new.guild_id,
            new.channel_id,
            new.user_id,
            new.prompt,
            i64::from(new.only_if_triggered),
            new.schedule_text,
            new.repeat_rule,
            new.tz,
            new.next_run_at,
            new.max_runs,
            new.created_at,
            new.watch_url,
            new.watch_etag,
            new.watch_last_modified,
            new.watch_hash,
            new.watch_snippet,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

const SELECT_TASK_COLS: &str = "id, guild_id, channel_id, user_id, prompt, only_if_triggered, \
    schedule_text, repeat_rule, tz, next_run_at, last_run_at, last_summary, \
    run_count, max_runs, paused, created_at, consecutive_failures, \
    watch_url, watch_etag, watch_last_modified, watch_hash, watch_snippet";

/// Looks up one routine by ID.
pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<RoutineTask>> {
    conn.query_row(
        &format!("SELECT {SELECT_TASK_COLS} FROM routines_tasks WHERE id = ?1"),
        [id],
        task_from_row,
    )
    .optional()
}

/// How many active (non-paused) routines `user_id` currently has across all channels.
pub fn count_active_for_user(conn: &Connection, user_id: u64) -> rusqlite::Result<usize> {
    conn.query_row(
        "SELECT count(*) FROM routines_tasks WHERE user_id = ?1 AND paused = 0",
        [user_id],
        |row| row.get(0),
    )
}

/// How many total routines (active + paused) `user_id` currently has across all channels.
pub fn count_total_for_user(conn: &Connection, user_id: u64) -> rusqlite::Result<usize> {
    conn.query_row(
        "SELECT count(*) FROM routines_tasks WHERE user_id = ?1",
        [user_id],
        |row| row.get(0),
    )
}

/// Returns `Some(paused)` if routine `id` still exists, or `None` if it was deleted.
pub fn task_state(conn: &Connection, id: i64) -> rusqlite::Result<Option<bool>> {
    conn.query_row(
        "SELECT paused FROM routines_tasks WHERE id = ?1",
        [id],
        |row| Ok(row.get::<_, i64>(0)? != 0),
    )
    .optional()
}

/// Atomically checks the daily scope budget (`max_runs_per_day`, 0 = unlimited) and reserves
/// a `routines_runs` slot before an AI turn begins. Returns `Some(run_id)` on success or
/// `None` if the daily budget is already exhausted.
pub fn reserve_run_slot(
    conn: &mut Connection,
    task_id: i64,
    scope: &str,
    ran_at: i64,
    day_start: i64,
    max_runs_per_day: usize,
) -> rusqlite::Result<Option<i64>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if max_runs_per_day > 0 {
        let runs_today: usize = tx.query_row(
            "SELECT count(*) FROM routines_runs WHERE scope = ?1 AND ran_at >= ?2",
            params![scope, day_start],
            |row| row.get(0),
        )?;
        if runs_today >= max_runs_per_day {
            return Ok(None);
        }
    }
    tx.execute(
        "INSERT INTO routines_runs (task_id, scope, ran_at, notified, summary, error)
         VALUES (?1, ?2, ?3, 0, NULL, NULL)",
        params![task_id, scope, ran_at],
    )?;
    let run_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Some(run_id))
}

/// Finalizes a reserved `routines_runs` row when execution was skipped before posting
/// (e.g. the task was cancelled or paused while the AI turn was in flight).
pub fn finish_skipped_run(conn: &Connection, run_id: i64, reason: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE routines_runs SET notified = 0, summary = ?2, error = NULL WHERE id = ?1",
        params![run_id, reason],
    )?;
    Ok(())
}

/// Lists `user_id`'s routines in the current server (`Some(guild_id)`) or in DMs (`None`),
/// active first then paused, soonest first.
pub fn list_for_user(
    conn: &Connection,
    user_id: u64,
    guild_id: Option<u64>,
) -> rusqlite::Result<Vec<RoutineTask>> {
    match guild_id {
        Some(guild) => {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {SELECT_TASK_COLS} FROM routines_tasks \
                 WHERE user_id = ?1 AND guild_id = ?2 \
                 ORDER BY paused ASC, next_run_at ASC"
            ))?;
            stmt.query_map(params![user_id, guild], task_from_row)?
                .collect()
        }
        None => {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {SELECT_TASK_COLS} FROM routines_tasks \
                 WHERE user_id = ?1 AND guild_id IS NULL \
                 ORDER BY paused ASC, next_run_at ASC"
            ))?;
            stmt.query_map([user_id], task_from_row)?.collect()
        }
    }
}

/// Lists all routines in a server (for bot admins), active first then paused, soonest first.
pub fn list_for_guild(conn: &Connection, guild_id: u64) -> rusqlite::Result<Vec<RoutineTask>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {SELECT_TASK_COLS} FROM routines_tasks \
         WHERE guild_id = ?1 \
         ORDER BY paused ASC, next_run_at ASC"
    ))?;
    stmt.query_map([guild_id], task_from_row)?.collect()
}

/// Active routines that are due at or before `now`, oldest first.
pub fn due(conn: &Connection, now: i64) -> rusqlite::Result<Vec<RoutineTask>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {SELECT_TASK_COLS} FROM routines_tasks \
         WHERE paused = 0 AND next_run_at <= ?1 \
         ORDER BY next_run_at ASC \
         LIMIT 20"
    ))?;
    stmt.query_map([now], task_from_row)?.collect()
}

/// When the scheduler should wake up next.
pub fn next_run_at(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT min(next_run_at) FROM routines_tasks WHERE paused = 0",
        [],
        |row| row.get(0),
    )
}

/// Pauses a routine. Returns whether the row existed and was updated.
pub fn pause(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE routines_tasks SET paused = 1 WHERE id = ?1 AND paused = 0",
        [id],
    )?;
    Ok(changed > 0)
}

/// Outcome of [`add_if_under_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddOutcome {
    Added(i64),
    ActiveLimitReached(usize),
    TotalLimitReached(usize),
}

/// Outcome of [`resume_if_under_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    Resumed,
    NotPausedOrMissing,
    ActiveLimitReached(usize),
}

/// Atomically checks per-user active/total routine caps and inserts `new` inside an
/// `IMMEDIATE` transaction so concurrent `schedule` calls cannot race past limits.
pub fn add_if_under_limit(
    conn: &mut Connection,
    new: &NewTask,
    max_active: usize,
    max_total: usize,
) -> rusqlite::Result<AddOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = count_active_for_user(&tx, new.user_id)?;
    if active >= max_active {
        return Ok(AddOutcome::ActiveLimitReached(active));
    }
    let total = count_total_for_user(&tx, new.user_id)?;
    if total >= max_total {
        return Ok(AddOutcome::TotalLimitReached(total));
    }
    let id = add(&tx, new)?;
    tx.commit()?;
    Ok(AddOutcome::Added(id))
}

/// Resumes a paused routine, clearing `consecutive_failures` and optionally moving
/// `next_run_at` forward so an overdue routine doesn't immediately double-fire.
#[cfg_attr(not(test), allow(dead_code))]
pub fn resume(conn: &Connection, id: i64, next_run_at: Option<i64>) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE routines_tasks
         SET paused = 0,
             consecutive_failures = 0,
             next_run_at = coalesce(?2, next_run_at)
         WHERE id = ?1 AND paused = 1",
        params![id, next_run_at],
    )?;
    Ok(changed > 0)
}

/// Atomically checks the owner's active routine limit and resumes `id` inside an `IMMEDIATE`
/// transaction so concurrent resume clicks/tool calls cannot race past `max_active`.
pub fn resume_if_under_limit(
    conn: &mut Connection,
    id: i64,
    owner: u64,
    next_run_at: Option<i64>,
    max_active: usize,
) -> rusqlite::Result<ResumeOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = count_active_for_user(&tx, owner)?;
    if active >= max_active {
        return Ok(ResumeOutcome::ActiveLimitReached(active));
    }
    let changed = tx.execute(
        "UPDATE routines_tasks
         SET paused = 0,
             consecutive_failures = 0,
             next_run_at = coalesce(?2, next_run_at)
         WHERE id = ?1 AND paused = 1",
        params![id, next_run_at],
    )?;
    if changed == 0 {
        return Ok(ResumeOutcome::NotPausedOrMissing);
    }
    tx.commit()?;
    Ok(ResumeOutcome::Resumed)
}

/// Atomically reads, validates, merges, and updates an existing routine in place without
/// changing its ID, run count, or pause state. Resets `consecutive_failures` so an edited
/// routine starts fresh. Uses an `IMMEDIATE` transaction so concurrent updates cannot clobber
/// untouched fields.
pub fn apply_patch(
    conn: &mut Connection,
    id: i64,
    patch: &TaskPatch,
) -> rusqlite::Result<PatchOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut task) = tx
        .query_row(
            &format!("SELECT {SELECT_TASK_COLS} FROM routines_tasks WHERE id = ?1"),
            [id],
            task_from_row,
        )
        .optional()?
    else {
        return Ok(PatchOutcome::NotFound);
    };

    if let Some(Some(max)) = patch.max_runs
        && max <= task.run_count
    {
        return Ok(PatchOutcome::MaxRunsTooLow {
            max,
            run_count: task.run_count,
        });
    }

    if let Some(prompt) = &patch.prompt {
        task.prompt = prompt.clone();
    }
    if let Some(only_if_triggered) = patch.only_if_triggered {
        task.only_if_triggered = only_if_triggered;
    }
    if let Some(schedule) = &patch.schedule {
        task.schedule_text = schedule.schedule_text.clone();
        task.repeat_rule = schedule.repeat_rule.clone();
        task.tz = schedule.tz.clone();
        task.next_run_at = schedule.next_run_at;
    }
    if let Some(max_runs) = patch.max_runs {
        task.max_runs = max_runs;
    }
    match &patch.watch {
        WatchPatch::Unchanged => {}
        WatchPatch::Clear => {
            task.watch_url = None;
            task.watch_etag = None;
            task.watch_last_modified = None;
            task.watch_hash = None;
            task.watch_snippet = None;
        }
        WatchPatch::Set {
            url,
            etag,
            last_modified,
            hash,
            snippet,
        } => {
            task.watch_url = Some(url.clone());
            task.watch_etag = etag.clone();
            task.watch_last_modified = last_modified.clone();
            task.watch_hash = hash.clone();
            task.watch_snippet = snippet.clone();
        }
    }
    task.consecutive_failures = 0;

    tx.execute(
        "UPDATE routines_tasks
         SET prompt = ?2,
             only_if_triggered = ?3,
             schedule_text = ?4,
             repeat_rule = ?5,
             tz = ?6,
             next_run_at = ?7,
             max_runs = ?8,
             watch_url = ?9,
             watch_etag = ?10,
             watch_last_modified = ?11,
             watch_hash = ?12,
             watch_snippet = ?13,
             consecutive_failures = 0
         WHERE id = ?1",
        params![
            id,
            task.prompt,
            i64::from(task.only_if_triggered),
            task.schedule_text,
            task.repeat_rule,
            task.tz,
            task.next_run_at,
            task.max_runs,
            task.watch_url,
            task.watch_etag,
            task.watch_last_modified,
            task.watch_hash,
            task.watch_snippet,
        ],
    )?;
    tx.commit()?;
    Ok(PatchOutcome::Updated(Box::new(task)))
}

/// Deletes a routine by ID. Returns whether a row was deleted.
pub fn delete(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    let deleted = conn.execute("DELETE FROM routines_tasks WHERE id = ?1", [id])?;
    Ok(deleted > 0)
}

/// Moves `next_run_at` without recording a run (used when a run is deferred by gating or
/// daily budget caps so the scheduler doesn't busy-loop).
pub fn defer_next_run(conn: &Connection, id: i64, next_run_at: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE routines_tasks SET next_run_at = ?2 WHERE id = ?1",
        params![id, next_run_at],
    )?;
    Ok(changed > 0)
}

/// Moves `next_run_at` without recording an AI run (used when a zero-cost `watch_url`
/// check finds no change or seeds an initial baseline, so it never consumes daily AI budget).
pub fn record_watch_unchanged(
    conn: &Connection,
    id: i64,
    ran_at: i64,
    next_run_at: Option<i64>,
    watch: &WatchUpdate,
) -> rusqlite::Result<()> {
    match next_run_at {
        Some(next) => {
            conn.execute(
                "UPDATE routines_tasks
                 SET last_run_at = ?2,
                     next_run_at = ?3,
                     consecutive_failures = 0,
                     watch_etag = coalesce(?4, watch_etag),
                     watch_last_modified = coalesce(?5, watch_last_modified),
                     watch_hash = coalesce(?6, watch_hash),
                     watch_snippet = coalesce(?7, watch_snippet)
                 WHERE id = ?1",
                params![
                    id,
                    ran_at,
                    next,
                    watch.etag,
                    watch.last_modified,
                    watch.hash,
                    watch.snippet,
                ],
            )?;
        }
        None => {
            conn.execute("DELETE FROM routines_tasks WHERE id = ?1", [id])?;
        }
    }
    Ok(())
}

/// Records a successful run in `routines_runs` (updating an already-reserved `run_id` row if
/// present, otherwise inserting) and either schedules the next occurrence (`Some(next_run_at)`)
/// or removes the finished routine (`None` for one-offs, or atomically when `run_count + 1 >= max_runs`).
#[allow(clippy::too_many_arguments)]
pub fn record_success(
    conn: &mut Connection,
    id: i64,
    run_id: Option<i64>,
    scope: &str,
    ran_at: i64,
    notified: bool,
    run_summary: Option<&str>,
    new_last_summary: Option<&str>,
    next_run_at: Option<i64>,
    watch: Option<&WatchUpdate>,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match run_id {
        Some(rid) => {
            tx.execute(
                "UPDATE routines_runs
                 SET notified = ?2, summary = ?3, error = NULL
                 WHERE id = ?1",
                params![rid, i64::from(notified), run_summary],
            )?;
        }
        None => {
            tx.execute(
                "INSERT INTO routines_runs (task_id, scope, ran_at, notified, summary, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![id, scope, ran_at, i64::from(notified), run_summary],
            )?;
        }
    }
    let current: Option<(u32, Option<u32>)> = tx
        .query_row(
            "SELECT run_count, max_runs FROM routines_tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((run_count, max_runs)) = current {
        let hit_max = max_runs.is_some_and(|max| run_count.saturating_add(1) >= max);
        match next_run_at {
            Some(next) if !hit_max => {
                let w = watch.cloned().unwrap_or_default();
                tx.execute(
                    "UPDATE routines_tasks
                     SET last_run_at = ?2,
                         last_summary = coalesce(?3, last_summary),
                         run_count = run_count + 1,
                         next_run_at = ?4,
                         consecutive_failures = 0,
                         watch_etag = coalesce(?5, watch_etag),
                         watch_last_modified = coalesce(?6, watch_last_modified),
                         watch_hash = coalesce(?7, watch_hash),
                         watch_snippet = coalesce(?8, watch_snippet)
                     WHERE id = ?1",
                    params![
                        id,
                        ran_at,
                        new_last_summary,
                        next,
                        w.etag,
                        w.last_modified,
                        w.hash,
                        w.snippet,
                    ],
                )?;
            }
            _ => {
                tx.execute("DELETE FROM routines_tasks WHERE id = ?1", [id])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Records a failed run in `routines_runs` (updating an already-reserved `run_id` row if
/// present, otherwise inserting), increments `consecutive_failures`, and auto-pauses the task
/// once failures reach `max_failures`. Returns `true` if auto-paused.
#[allow(clippy::too_many_arguments)]
pub fn record_failure(
    conn: &mut Connection,
    id: i64,
    run_id: Option<i64>,
    scope: &str,
    ran_at: i64,
    error: &str,
    retry_at: i64,
    max_failures: u32,
) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match run_id {
        Some(rid) => {
            tx.execute(
                "UPDATE routines_runs
                 SET notified = 0, summary = NULL, error = ?2
                 WHERE id = ?1",
                params![rid, error],
            )?;
        }
        None => {
            tx.execute(
                "INSERT INTO routines_runs (task_id, scope, ran_at, notified, summary, error)
                 VALUES (?1, ?2, ?3, 0, NULL, ?4)",
                params![id, scope, ran_at, error],
            )?;
        }
    }
    let failures: Option<u32> = tx
        .query_row(
            "SELECT consecutive_failures FROM routines_tasks WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(prev_failures) = failures else {
        tx.commit()?;
        return Ok(false);
    };
    let next_failures = prev_failures.saturating_add(1);
    let auto_paused = next_failures >= max_failures;
    if auto_paused {
        tx.execute(
            "UPDATE routines_tasks
             SET consecutive_failures = ?2, paused = 1
             WHERE id = ?1",
            params![id, next_failures],
        )?;
    } else {
        tx.execute(
            "UPDATE routines_tasks
             SET consecutive_failures = ?2, next_run_at = ?3
             WHERE id = ?1",
            params![id, next_failures, retry_at],
        )?;
    }
    tx.commit()?;
    Ok(auto_paused)
}

/// Counts recorded runs for `scope` since `since` (typically UTC midnight for `max_runs_per_day`).
#[cfg(test)]
pub fn count_runs_since(conn: &Connection, scope: &str, since: i64) -> rusqlite::Result<usize> {
    conn.query_row(
        "SELECT count(*) FROM routines_runs WHERE scope = ?1 AND ran_at >= ?2",
        params![scope, since],
        |row| row.get(0),
    )
}

/// Removes run history rows older than `before`.
pub fn purge_old_runs(conn: &Connection, before: i64) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM routines_runs WHERE ran_at < ?1", [before])
}

/// Control panel statistics.
pub fn stats(conn: &Connection, day_start: i64) -> rusqlite::Result<Stats> {
    let (active, paused, failing, next_run_at): (usize, usize, usize, Option<i64>) = conn
        .query_row(
            "SELECT count(*) FILTER (WHERE paused = 0),
                    count(*) FILTER (WHERE paused != 0),
                    count(*) FILTER (WHERE consecutive_failures > 0),
                    min(next_run_at) FILTER (WHERE paused = 0)
             FROM routines_tasks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    let runs_today: usize = conn.query_row(
        "SELECT count(*) FROM routines_runs WHERE ran_at >= ?1",
        [day_start],
        |row| row.get(0),
    )?;
    Ok(Stats {
        active,
        paused,
        failing,
        next_run_at,
        runs_today,
    })
}

/// The most recent `limit` recorded executions of `task_id`, newest first.
pub fn recent_runs(
    conn: &Connection,
    task_id: i64,
    limit: usize,
) -> rusqlite::Result<Vec<RoutineRun>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, task_id, scope, ran_at, notified, summary, error
         FROM routines_runs WHERE task_id = ?1 ORDER BY ran_at DESC, id DESC LIMIT ?2",
    )?;
    stmt.query_map(params![task_id, limit as i64], |row| {
        Ok(RoutineRun {
            id: row.get(0)?,
            task_id: row.get(1)?,
            scope: row.get(2)?,
            ran_at: row.get(3)?,
            notified: row.get::<_, i64>(4)? != 0,
            summary: row.get(5)?,
            error: row.get(6)?,
        })
    })?
    .collect()
}

#[cfg(test)]
pub fn runs_for_task(conn: &Connection, task_id: i64) -> rusqlite::Result<Vec<RoutineRun>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, task_id, scope, ran_at, notified, summary, error
         FROM routines_runs WHERE task_id = ?1 ORDER BY ran_at ASC, id ASC",
    )?;
    stmt.query_map([task_id], |row| {
        Ok(RoutineRun {
            id: row.get(0)?,
            task_id: row.get(1)?,
            scope: row.get(2)?,
            ran_at: row.get(3)?,
            notified: row.get::<_, i64>(4)? != 0,
            summary: row.get(5)?,
            error: row.get(6)?,
        })
    })?
    .collect()
}

fn task_from_row(row: &Row) -> rusqlite::Result<RoutineTask> {
    Ok(RoutineTask {
        id: row.get(0)?,
        guild_id: row.get(1)?,
        channel_id: row.get(2)?,
        user_id: row.get(3)?,
        prompt: row.get(4)?,
        only_if_triggered: row.get::<_, i64>(5)? != 0,
        schedule_text: row.get(6)?,
        repeat_rule: row.get(7)?,
        tz: row.get(8)?,
        next_run_at: row.get(9)?,
        last_run_at: row.get(10)?,
        last_summary: row.get(11)?,
        run_count: row.get(12)?,
        max_runs: row.get(13)?,
        paused: row.get::<_, i64>(14)? != 0,
        created_at: row.get(15)?,
        consecutive_failures: row.get(16)?,
        watch_url: row.get(17)?,
        watch_etag: row.get(18)?,
        watch_last_modified: row.get(19)?,
        watch_hash: row.get(20)?,
        watch_snippet: row.get(21)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    fn conn() -> Connection {
        test_connection("routines", MIGRATIONS)
    }

    fn sample_task(user_id: u64, guild_id: Option<u64>, next_run_at: i64) -> NewTask {
        NewTask {
            guild_id,
            channel_id: 100,
            user_id,
            prompt: "Check Rust release notes".into(),
            only_if_triggered: true,
            schedule_text: "every day at 9:00".into(),
            repeat_rule: Some("every day at 9:00 UTC".into()),
            tz: "UTC".into(),
            next_run_at,
            max_runs: None,
            created_at: 1_000,
            watch_url: None,
            watch_etag: None,
            watch_last_modified: None,
            watch_hash: None,
            watch_snippet: None,
        }
    }

    #[test]
    fn crud_list_and_auth_checks() {
        let conn = conn();
        let id1 = add(&conn, &sample_task(1, Some(10), 2_000)).unwrap();
        let id2 = add(&conn, &sample_task(1, Some(10), 1_500)).unwrap();
        let id_dm = add(&conn, &sample_task(1, None, 1_800)).unwrap();
        let id_other = add(&conn, &sample_task(2, Some(10), 1_200)).unwrap();

        let task1 = get(&conn, id1).unwrap().unwrap();
        assert_eq!(task1.prompt, "Check Rust release notes");
        assert!(task1.only_if_triggered);
        assert!(!task1.paused);
        assert_eq!(task1.consecutive_failures, 0);

        // Auth checks: creator or bot admin in guilds; strictly creator in DMs.
        assert!(can_manage(&task1, 1, false));
        assert!(!can_manage(&task1, 2, false));
        assert!(can_manage(&task1, 2, true));

        let task_dm = get(&conn, id_dm).unwrap().unwrap();
        assert!(can_manage(&task_dm, 1, false));
        assert!(!can_manage(&task_dm, 2, false));
        assert!(!can_manage(&task_dm, 2, true));

        // Edit auth: creator or bot owner in guilds; never non-owner admin; strictly creator in DMs.
        assert!(can_edit(&task1, 1, false));
        assert!(!can_edit(&task1, 2, false));
        assert!(can_edit(&task1, 2, true));
        assert!(can_edit(&task_dm, 1, false));
        assert!(!can_edit(&task_dm, 2, true));

        // Trigger (run/resume) auth: non-owner admin can trigger non-owner guild routines,
        // but cannot trigger owner-authored routines or any other user's DM routines.
        assert!(can_trigger(&task1, 1, false, false, true));
        assert!(can_trigger(&task1, 2, true, false, false));
        assert!(!can_trigger(&task1, 2, true, false, true));
        assert!(can_trigger(&task1, 2, false, true, true));
        assert!(!can_trigger(&task_dm, 2, true, true, false));

        // Scoped listing: user's server tasks vs user's DM tasks vs admin guild list.
        let user_guild: Vec<i64> = list_for_user(&conn, 1, Some(10))
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(user_guild, [id2, id1]);

        let user_dm: Vec<i64> = list_for_user(&conn, 1, None)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(user_dm, [id_dm]);

        let all_guild: Vec<i64> = list_for_guild(&conn, 10)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(all_guild, [id_other, id2, id1]);

        assert_eq!(count_active_for_user(&conn, 1).unwrap(), 3);
        assert_eq!(count_total_for_user(&conn, 1).unwrap(), 3);

        // Pause and resume.
        assert!(pause(&conn, id1).unwrap());
        assert!(!pause(&conn, id1).unwrap()); // already paused
        assert_eq!(count_active_for_user(&conn, 1).unwrap(), 2);
        assert_eq!(count_total_for_user(&conn, 1).unwrap(), 3);
        assert!(get(&conn, id1).unwrap().unwrap().paused);
        assert_eq!(task_state(&conn, id1).unwrap(), Some(true));
        assert_eq!(task_state(&conn, id2).unwrap(), Some(false));

        assert!(resume(&conn, id1, Some(3_000)).unwrap());
        assert!(!resume(&conn, id1, None).unwrap()); // already active
        let resumed = get(&conn, id1).unwrap().unwrap();
        assert!(!resumed.paused);
        assert_eq!(resumed.next_run_at, 3_000);

        // Delete.
        assert!(delete(&conn, id2).unwrap());
        assert!(!delete(&conn, id2).unwrap());
        assert!(get(&conn, id2).unwrap().is_none());
        assert_eq!(task_state(&conn, id2).unwrap(), None);
        assert_eq!(count_total_for_user(&conn, 1).unwrap(), 2);
    }

    #[test]
    fn daily_budget_and_success_recording() {
        let mut conn = conn();
        let id = add(&conn, &sample_task(1, Some(10), 1_000)).unwrap();
        let scope = scope_key(Some(10), 1);

        // Record a silent NO_NOTIFY run (notified = false, last_summary stays None).
        record_success(
            &mut conn,
            id,
            None,
            &scope,
            1_000,
            false,
            Some("Nothing new"),
            None,
            Some(2_000),
            None,
        )
        .unwrap();
        let after_silent = get(&conn, id).unwrap().unwrap();
        assert_eq!(after_silent.run_count, 1);
        assert_eq!(after_silent.last_run_at, Some(1_000));
        assert_eq!(after_silent.last_summary, None);
        assert_eq!(after_silent.next_run_at, 2_000);

        // Record a notified run that updates last_summary.
        record_success(
            &mut conn,
            id,
            None,
            &scope,
            2_000,
            true,
            Some("Rust 1.90 released"),
            Some("Rust 1.90 released"),
            Some(3_000),
            None,
        )
        .unwrap();
        let after_notified = get(&conn, id).unwrap().unwrap();
        assert_eq!(after_notified.run_count, 2);
        assert_eq!(
            after_notified.last_summary.as_deref(),
            Some("Rust 1.90 released")
        );

        // Daily budget counts all runs in scope since day_start.
        assert_eq!(count_runs_since(&conn, &scope, 500).unwrap(), 2);
        assert_eq!(count_runs_since(&conn, &scope, 1_500).unwrap(), 1);
        assert_eq!(
            count_runs_since(&conn, &scope_key(Some(99), 1), 500).unwrap(),
            0
        );

        // Final run (next_run_at = None) deletes the task but keeps run history for budget/stats.
        record_success(
            &mut conn,
            id,
            None,
            &scope,
            3_000,
            true,
            Some("Final run"),
            Some("Final run"),
            None,
            None,
        )
        .unwrap();
        assert!(get(&conn, id).unwrap().is_none());
        assert_eq!(count_runs_since(&conn, &scope, 500).unwrap(), 3);
        let runs = runs_for_task(&conn, id).unwrap();
        assert_eq!(runs.len(), 3);
        assert!(!runs[0].notified);
        assert!(runs[1].notified);
        assert!(runs[2].notified);
    }

    #[test]
    fn consecutive_failures_auto_pause_at_five() {
        let mut conn = conn();
        let id = add(&conn, &sample_task(1, Some(10), 1_000)).unwrap();
        let scope = scope_key(Some(10), 1);

        for attempt in 1..=4 {
            let paused = record_failure(
                &mut conn,
                id,
                None,
                &scope,
                1_000 + i64::from(attempt) * 60,
                "timeout",
                1_000 + i64::from(attempt + 1) * 60,
                5,
            )
            .unwrap();
            assert!(!paused, "should not pause on failure {attempt}");
            let task = get(&conn, id).unwrap().unwrap();
            assert!(!task.paused);
            assert_eq!(task.consecutive_failures, attempt);
        }

        // 5th consecutive failure auto-pauses the task.
        let paused =
            record_failure(&mut conn, id, None, &scope, 1_300, "timeout", 1_600, 5).unwrap();
        assert!(paused);
        let task = get(&conn, id).unwrap().unwrap();
        assert!(task.paused);
        assert_eq!(task.consecutive_failures, 5);
        assert!(due(&conn, 10_000).unwrap().is_empty());

        // Resuming clears consecutive_failures.
        assert!(resume(&conn, id, Some(2_000)).unwrap());
        let resumed = get(&conn, id).unwrap().unwrap();
        assert!(!resumed.paused);
        assert_eq!(resumed.consecutive_failures, 0);
        assert_eq!(resumed.next_run_at, 2_000);
    }

    #[test]
    fn stats_and_purge() {
        let mut conn = conn();
        let active_id = add(&conn, &sample_task(1, Some(10), 5_000)).unwrap();
        let paused_id = add(&conn, &sample_task(1, Some(10), 3_000)).unwrap();
        pause(&conn, paused_id).unwrap();

        let scope = scope_key(Some(10), 1);
        record_success(
            &mut conn,
            active_id,
            None,
            &scope,
            1_000,
            true,
            Some("old"),
            None,
            Some(5_000),
            None,
        )
        .unwrap();
        record_success(
            &mut conn,
            active_id,
            None,
            &scope,
            9_000,
            true,
            Some("today"),
            None,
            Some(5_000),
            None,
        )
        .unwrap();

        assert_eq!(
            stats(&conn, 8_000).unwrap(),
            Stats {
                active: 1,
                paused: 1,
                failing: 0,
                next_run_at: Some(5_000),
                runs_today: 1,
            }
        );

        assert_eq!(purge_old_runs(&conn, 5_000).unwrap(), 1);
        assert_eq!(runs_for_task(&conn, active_id).unwrap().len(), 1);
    }

    #[test]
    fn reserve_run_slot_enforces_daily_budget_and_updates_in_place() {
        let mut conn = conn();
        let id = add(&conn, &sample_task(1, Some(10), 1_000)).unwrap();
        let scope = scope_key(Some(10), 1);

        // Daily cap of 2: first two reservations succeed, third is rejected immediately
        // even before the first two have finished recording outcomes.
        let r1 = reserve_run_slot(&mut conn, id, &scope, 1_000, 0, 2)
            .unwrap()
            .expect("first slot");
        let r2 = reserve_run_slot(&mut conn, id, &scope, 1_001, 0, 2)
            .unwrap()
            .expect("second slot");
        assert_eq!(
            reserve_run_slot(&mut conn, id, &scope, 1_002, 0, 2).unwrap(),
            None
        );

        // Updating the reserved rows must not insert duplicate rows.
        record_success(
            &mut conn,
            id,
            Some(r1),
            &scope,
            1_000,
            true,
            Some("done"),
            Some("done"),
            Some(2_000),
            None,
        )
        .unwrap();
        finish_skipped_run(&conn, r2, "paused while running").unwrap();

        let runs = runs_for_task(&conn, id).unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs[0].notified);
        assert_eq!(runs[0].summary.as_deref(), Some("done"));
        assert!(!runs[1].notified);
        assert_eq!(runs[1].summary.as_deref(), Some("paused while running"));
    }

    #[test]
    fn record_success_atomically_deletes_at_max_runs() {
        let mut conn = conn();
        let mut task = sample_task(1, Some(10), 1_000);
        task.max_runs = Some(2);
        let id = add(&conn, &task).unwrap();
        let scope = scope_key(Some(10), 1);

        // First run: run_count 0 -> 1 (< 2), task stays scheduled.
        let r1 = reserve_run_slot(&mut conn, id, &scope, 1_000, 0, 10)
            .unwrap()
            .unwrap();
        record_success(
            &mut conn,
            id,
            Some(r1),
            &scope,
            1_000,
            true,
            Some("first"),
            Some("first"),
            Some(2_000),
            None,
        )
        .unwrap();
        assert_eq!(get(&conn, id).unwrap().unwrap().run_count, 1);

        // Second run: even if caller passed Some(3_000), live run_count + 1 == max_runs (2)
        // causes atomic deletion inside record_success.
        let r2 = reserve_run_slot(&mut conn, id, &scope, 2_000, 0, 10)
            .unwrap()
            .unwrap();
        record_success(
            &mut conn,
            id,
            Some(r2),
            &scope,
            2_000,
            true,
            Some("second"),
            Some("second"),
            Some(3_000),
            None,
        )
        .unwrap();
        assert!(get(&conn, id).unwrap().is_none());
        assert_eq!(runs_for_task(&conn, id).unwrap().len(), 2);
    }

    #[test]
    fn watch_unchanged_advances_schedule_without_consuming_ai_budget() {
        let conn = conn();
        let mut t = sample_task(1, Some(10), 1_000);
        t.watch_url = Some("https://example.com/feed.xml".into());
        t.watch_hash = Some("abc".into());
        let id = add(&conn, &t).unwrap();
        let scope = scope_key(Some(10), 1);

        record_watch_unchanged(
            &conn,
            id,
            1_000,
            Some(2_800),
            &WatchUpdate {
                etag: Some("\"v2\"".into()),
                last_modified: None,
                hash: None,
                snippet: None,
            },
        )
        .unwrap();

        let updated = get(&conn, id).unwrap().unwrap();
        assert_eq!(updated.next_run_at, 2_800);
        assert_eq!(updated.watch_etag.as_deref(), Some("\"v2\""));
        assert_eq!(updated.watch_hash.as_deref(), Some("abc"));
        // Zero AI runs recorded -> daily budget untouched!
        assert_eq!(count_runs_since(&conn, &scope, 0).unwrap(), 0);
    }

    #[test]
    fn update_modifies_routine_in_place_preserving_id_and_history() {
        let mut conn = conn();
        let id = add(&conn, &sample_task(1, Some(10), 2_000)).unwrap();
        let scope = scope_key(Some(10), 1);

        // Simulate one successful run and one failure so we verify what is preserved vs reset.
        record_success(
            &mut conn,
            id,
            None,
            &scope,
            2_000,
            true,
            Some("First summary"),
            Some("First summary"),
            Some(3_000),
            None,
        )
        .unwrap();
        record_failure(&mut conn, id, None, &scope, 3_000, "blip", 3_300, 5).unwrap();
        assert_eq!(get(&conn, id).unwrap().unwrap().consecutive_failures, 1);

        let patch = TaskPatch {
            prompt: Some("Updated Antigravity routine prompt".into()),
            only_if_triggered: Some(false),
            schedule: Some(SchedulePatch {
                schedule_text: "every month on the 1st at 9:00".into(),
                repeat_rule: Some("every month on the 1st at 9:00 Europe/Oslo".into()),
                tz: "Europe/Oslo".into(),
                next_run_at: 9_000,
            }),
            max_runs: Some(Some(12)),
            watch: WatchPatch::Set {
                url: "https://example.com/status".into(),
                etag: Some("\"v1\"".into()),
                last_modified: None,
                hash: Some("hash1".into()),
                snippet: Some("ok".into()),
            },
        };
        let PatchOutcome::Updated(updated) = apply_patch(&mut conn, id, &patch).unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(
            apply_patch(&mut conn, 999_999, &patch).unwrap(),
            PatchOutcome::NotFound
        );

        assert_eq!(updated.id, id);
        assert_eq!(updated.prompt, "Updated Antigravity routine prompt");
        assert!(!updated.only_if_triggered);
        assert_eq!(updated.schedule_text, "every month on the 1st at 9:00");
        assert_eq!(
            updated.repeat_rule.as_deref(),
            Some("every month on the 1st at 9:00 Europe/Oslo")
        );
        assert_eq!(updated.tz, "Europe/Oslo");
        assert_eq!(updated.next_run_at, 9_000);
        assert_eq!(updated.max_runs, Some(12));
        assert_eq!(
            updated.watch_url.as_deref(),
            Some("https://example.com/status")
        );
        assert_eq!(updated.watch_etag.as_deref(), Some("\"v1\""));
        assert_eq!(updated.watch_hash.as_deref(), Some("hash1"));
        // Preserved metadata + reset failure streak.
        assert_eq!(updated.run_count, 1);
        assert_eq!(updated.last_summary.as_deref(), Some("First summary"));
        assert_eq!(updated.created_at, 1_000);
        assert!(!updated.paused);
        assert_eq!(updated.consecutive_failures, 0);

        // Partial patch preserves untouched fields (including concurrent pause and existing watch).
        assert!(pause(&conn, id).unwrap());
        let partial = TaskPatch {
            prompt: Some("Only prompt changed".into()),
            ..TaskPatch::default()
        };
        let PatchOutcome::Updated(after_partial) = apply_patch(&mut conn, id, &partial).unwrap()
        else {
            panic!("expected Updated");
        };
        assert_eq!(after_partial.prompt, "Only prompt changed");
        assert!(after_partial.paused);
        assert_eq!(after_partial.next_run_at, 9_000);
        assert_eq!(
            after_partial.watch_url.as_deref(),
            Some("https://example.com/status")
        );
        assert_eq!(after_partial.watch_hash.as_deref(), Some("hash1"));

        // Clearing watch_url and validating live run_count against max_runs atomically.
        let clear_watch = TaskPatch {
            watch: WatchPatch::Clear,
            max_runs: Some(None),
            ..TaskPatch::default()
        };
        let PatchOutcome::Updated(after_clear) = apply_patch(&mut conn, id, &clear_watch).unwrap()
        else {
            panic!("expected Updated");
        };
        assert_eq!(after_clear.watch_url, None);
        assert_eq!(after_clear.watch_hash, None);
        assert_eq!(after_clear.max_runs, None);

        let bad_max = TaskPatch {
            max_runs: Some(Some(1)), // live run_count is already 1
            ..TaskPatch::default()
        };
        assert_eq!(
            apply_patch(&mut conn, id, &bad_max).unwrap(),
            PatchOutcome::MaxRunsTooLow {
                max: 1,
                run_count: 1
            }
        );
    }

    #[test]
    fn recent_runs_returns_newest_first_up_to_limit() {
        let mut conn = conn();
        let id = add(&conn, &sample_task(100, Some(10), 2_000)).unwrap();
        for (i, ts) in [1_000_i64, 2_000, 3_000, 4_000].into_iter().enumerate() {
            record_success(
                &mut conn,
                id,
                None,
                "guild:10",
                ts,
                i % 2 == 0,
                Some(&format!("run {i}")),
                Some(&format!("run {i}")),
                Some(ts + 3600),
                None,
            )
            .unwrap();
        }
        let recent = recent_runs(&conn, id, 3).unwrap();
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[0].ran_at, 4_000);
        assert_eq!(recent[0].summary.as_deref(), Some("run 3"));
        assert_eq!(recent[1].ran_at, 3_000);
        assert_eq!(recent[2].ran_at, 2_000);
    }
}
