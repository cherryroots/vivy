//! The reminder tables and every query on them. Plain synchronous `rusqlite`; the async code
//! runs these through `ctx.db.call(...)`, and the tests run them on an in-memory database.

use rusqlite::{Connection, OptionalExtension, Row, params};

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE reminders (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL,
        channel_id INTEGER NOT NULL,
        guild_id INTEGER,                 -- NULL in DMs
        message TEXT NOT NULL,
        fire_at INTEGER NOT NULL,         -- unix seconds
        created_at INTEGER NOT NULL,
        next_try_at INTEGER NOT NULL,     -- fire_at, moved later after a failed send
        attempts INTEGER NOT NULL DEFAULT 0,
        sent_at INTEGER                   -- set once delivered, kept a while for snoozing
    );
    CREATE INDEX reminders_due ON reminders (sent_at, next_try_at);
    CREATE INDEX reminders_user ON reminders (user_id, sent_at, fire_at);
    CREATE TABLE reminder_images (
        reminder_id INTEGER NOT NULL REFERENCES reminders (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        filename TEXT NOT NULL,
        data BLOB NOT NULL,
        PRIMARY KEY (reminder_id, position)
    );",
    // 2: link back to the message that set the reminder, and count images that couldn't be
    // saved, so the delivered reminder can say so.
    "ALTER TABLE reminders ADD COLUMN source_message_id INTEGER;
    ALTER TABLE reminders ADD COLUMN missing_images INTEGER NOT NULL DEFAULT 0;",
    // 3: recurring reminders. How it repeats, as text parse::parse_repeat reads
    // ("every monday at 09:00 Europe/Oslo"); NULL for a one-off reminder.
    "ALTER TABLE reminders ADD COLUMN repeat TEXT;",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub filename: String,
    pub data: Vec<u8>,
}

/// What's needed to create a reminder.
#[derive(Debug, Clone)]
pub struct NewReminder {
    pub user_id: u64,
    pub channel_id: u64,
    pub guild_id: Option<u64>,
    pub message: String,
    pub fire_at: i64,
    pub created_at: i64,
    /// The "@Vivy remind me ..." message, if known (imported reminders don't have it).
    pub source_message_id: Option<u64>,
    /// Attachments that couldn't be saved (too big, or the download failed).
    pub missing_images: u32,
    pub images: Vec<Image>,
    /// How it repeats ([`crate::util::schedule::describe_repeat`]), or `None` for a one-off.
    pub repeat: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reminder {
    pub id: i64,
    pub user_id: u64,
    pub channel_id: u64,
    pub guild_id: Option<u64>,
    pub message: String,
    pub fire_at: i64,
    pub created_at: i64,
    pub attempts: u32,
    pub source_message_id: Option<u64>,
    pub missing_images: u32,
    pub images: Vec<Image>,
    pub repeat: Option<String>,
}

/// A pending reminder in `/reminders`.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub id: i64,
    pub channel_id: u64,
    pub guild_id: Option<u64>,
    pub message: String,
    pub fire_at: i64,
    pub image_count: usize,
    pub repeat: Option<String>,
}

/// Stats for the control panel.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub pending: usize,
    pub failing: usize,
    pub next_fire_at: Option<i64>,
    /// Sent in the last week (sent reminders are kept that long, for snoozing).
    pub sent_this_week: usize,
}

/// Adds a reminder and its images. Call inside a transaction (see [`add`]).
pub fn insert(conn: &Connection, new: &NewReminder) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO reminders (user_id, channel_id, guild_id, message, fire_at, created_at,
                                source_message_id, missing_images, repeat, next_try_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?5)",
        params![
            new.user_id,
            new.channel_id,
            new.guild_id,
            new.message,
            new.fire_at,
            new.created_at,
            new.source_message_id,
            new.missing_images,
            new.repeat
        ],
    )?;
    let id = conn.last_insert_rowid();
    for (position, image) in new.images.iter().enumerate() {
        conn.execute(
            "INSERT INTO reminder_images (reminder_id, position, filename, data) VALUES (?1, ?2, ?3, ?4)",
            params![id, position, image.filename, image.data],
        )?;
    }
    Ok(id)
}

/// Adds a reminder in its own transaction, so it's saved with all its images or not at all.
pub fn add(conn: &mut Connection, new: &NewReminder) -> rusqlite::Result<i64> {
    let tx = conn.transaction()?;
    let id = insert(&tx, new)?;
    tx.commit()?;
    Ok(id)
}

/// When the scheduler should wake up next.
pub fn next_try_at(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT min(next_try_at) FROM reminders WHERE sent_at IS NULL",
        [],
        |row| row.get(0),
    )
}

/// Reminders that should be sent now, oldest first. Their `images` are left empty: up to
/// 50 reminders' pictures would all sit in memory at once, so the sender loads each one's
/// with [`images`] just before sending it.
pub fn due(conn: &Connection, now: i64) -> rusqlite::Result<Vec<Reminder>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, user_id, channel_id, guild_id, message, fire_at, created_at, attempts,
                source_message_id, missing_images, repeat
         FROM reminders WHERE sent_at IS NULL AND next_try_at <= ?1
         ORDER BY next_try_at LIMIT 50",
    )?;
    stmt.query_map([now], reminder_from_row)?
        .collect::<Result<Vec<_>, _>>()
}

/// Who owns reminder `id`, without loading its images.
pub fn owner(conn: &Connection, id: i64) -> rusqlite::Result<Option<u64>> {
    conn.query_row("SELECT user_id FROM reminders WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .optional()
}

/// Any reminder by ID, sent or not.
#[cfg(test)]
pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<Reminder>> {
    let reminder = conn
        .query_row(
            "SELECT id, user_id, channel_id, guild_id, message, fire_at, created_at, attempts,
                    source_message_id, missing_images, repeat
             FROM reminders WHERE id = ?1",
            [id],
            reminder_from_row,
        )
        .optional()?;
    match reminder {
        Some(mut reminder) => {
            reminder.images = images(conn, id)?;
            Ok(Some(reminder))
        }
        None => Ok(None),
    }
}

/// Marks a pending reminder as sent, only if it is still pending at `fire_at`
/// (so cancelling or editing it while delivery was in flight wins).
/// Returns whether the row was updated.
pub fn mark_sent(conn: &Connection, id: i64, fire_at: i64, now: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE reminders SET sent_at = ?3 WHERE id = ?1 AND sent_at IS NULL AND fire_at = ?2",
        params![id, fire_at, now],
    )?;
    Ok(changed > 0)
}

/// Queues the next time of a recurring reminder due at `fire_at` and copies the delivered
/// occurrence's `reminder_images` rows to the new ID so snoozing the delivered reminder
/// within the 7-day retention window keeps its images. `purge_sent` cleans up the delivered
/// occurrence's copy via `ON DELETE CASCADE`. Call inside a transaction, like [`insert`].
/// Returns the new reminder's ID.
pub fn repeat(conn: &Connection, reminder: &Reminder, fire_at: i64) -> rusqlite::Result<i64> {
    let next = NewReminder {
        user_id: reminder.user_id,
        channel_id: reminder.channel_id,
        guild_id: reminder.guild_id,
        message: reminder.message.clone(),
        fire_at,
        created_at: reminder.created_at,
        source_message_id: reminder.source_message_id,
        missing_images: reminder.missing_images,
        images: Vec::new(),
        repeat: reminder.repeat.clone(),
    };
    let next_id = insert(conn, &next)?;
    conn.execute(
        "INSERT INTO reminder_images (reminder_id, position, filename, data)
         SELECT ?2, position, filename, data FROM reminder_images WHERE reminder_id = ?1",
        params![reminder.id, next_id],
    )?;
    Ok(next_id)
}

/// Reads a reminder's live `message` and `repeat` without loading images.
/// Used inside the delivery transaction so an in-flight text edit isn't reverted on repeat.
pub fn live_message_and_repeat(
    conn: &Connection,
    id: i64,
) -> rusqlite::Result<Option<(String, Option<String>)>> {
    conn.query_row(
        "SELECT message, repeat FROM reminders WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Defers a pending reminder's next delivery attempt without counting a failure (used when
/// reminders are gated off in its guild/channel). Only matches if still pending at `fire_at`.
pub fn defer_pending(
    conn: &Connection,
    id: i64,
    fire_at: i64,
    next_try_at: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE reminders SET next_try_at = ?3
         WHERE id = ?1 AND sent_at IS NULL AND fire_at = ?2",
        params![id, fire_at, next_try_at],
    )?;
    Ok(())
}

/// Snoozes a delivered reminder of `user_id`: it becomes pending again, due at `fire_at`.
/// One UPDATE that only matches a sent reminder, so two quick presses can't snooze it
/// twice. A snoozed recurring reminder comes back once: its next time is already queued
/// separately. Returns whether it was snoozed.
pub fn snooze(conn: &Connection, id: i64, user_id: u64, fire_at: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE reminders
         SET fire_at = ?3, next_try_at = ?3, attempts = 0, sent_at = NULL, repeat = NULL
         WHERE id = ?1 AND user_id = ?2 AND sent_at IS NOT NULL",
        params![id, user_id, fire_at],
    )?;
    Ok(changed > 0)
}

/// Records a failed send and when to try again, only if the reminder is still pending at
/// `fire_at`.
pub fn mark_failed(
    conn: &Connection,
    id: i64,
    fire_at: i64,
    next_try_at: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE reminders SET attempts = attempts + 1, next_try_at = ?3
         WHERE id = ?1 AND sent_at IS NULL AND fire_at = ?2",
        params![id, fire_at, next_try_at],
    )?;
    Ok(())
}

/// Deletes a pending reminder, but only if it belongs to `user_id`.
/// Returns whether anything was deleted.
pub fn delete_pending(conn: &Connection, id: i64, user_id: u64) -> rusqlite::Result<bool> {
    let deleted = conn.execute(
        "DELETE FROM reminders WHERE id = ?1 AND user_id = ?2 AND sent_at IS NULL",
        params![id, user_id],
    )?;
    Ok(deleted > 0)
}

/// Deletes a pending reminder belonging to `user_id` within `guild_id` (`None` = DMs only).
/// Returns whether anything was deleted.
pub fn delete_pending_in_scope(
    conn: &Connection,
    id: i64,
    user_id: u64,
    guild_id: Option<u64>,
) -> rusqlite::Result<bool> {
    let deleted = conn.execute(
        "DELETE FROM reminders
         WHERE id = ?1 AND user_id = ?2 AND guild_id IS ?3 AND sent_at IS NULL",
        params![id, user_id, guild_id],
    )?;
    Ok(deleted > 0)
}

/// A new time for a pending reminder: when it's due, and how it repeats from then on
/// (`None` makes it a one-off).
#[derive(Debug, Clone)]
pub struct Reschedule {
    pub fire_at: i64,
    pub repeat: Option<String>,
}

/// Changes a pending reminder of `user_id` within `guild_id` (`None` = DMs only): its text,
/// its time, or both. `None` keeps that part as it is; the channel, images and link stay.
/// A new time also starts its sending over (`next_try_at`, `attempts`), so a reminder that
/// was failing to send is tried fresh at the new time. One UPDATE that only matches the
/// owner's pending reminder in that scope. Returns whether it was changed.
pub fn edit_pending_in_scope(
    conn: &Connection,
    id: i64,
    user_id: u64,
    guild_id: Option<u64>,
    message: Option<&str>,
    when: Option<&Reschedule>,
) -> rusqlite::Result<bool> {
    let changed = match when {
        Some(when) => conn.execute(
            "UPDATE reminders
             SET message = coalesce(?4, message), fire_at = ?5, next_try_at = ?5,
                 attempts = 0, repeat = ?6
             WHERE id = ?1 AND user_id = ?2 AND guild_id IS ?3 AND sent_at IS NULL",
            params![id, user_id, guild_id, message, when.fire_at, when.repeat],
        )?,
        None => conn.execute(
            "UPDATE reminders SET message = coalesce(?4, message)
             WHERE id = ?1 AND user_id = ?2 AND guild_id IS ?3 AND sent_at IS NULL",
            params![id, user_id, guild_id, message],
        )?,
    };
    Ok(changed > 0)
}

/// Deletes a reminder outright (after giving up on sending it).
pub fn delete(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM reminders WHERE id = ?1", [id])?;
    Ok(())
}

/// Deletes a pending reminder outright (after a permanent error), only if it is still
/// pending at `fire_at`. Returns whether a row was deleted.
pub fn delete_pending_at(conn: &Connection, id: i64, fire_at: i64) -> rusqlite::Result<bool> {
    let deleted = conn.execute(
        "DELETE FROM reminders WHERE id = ?1 AND sent_at IS NULL AND fire_at = ?2",
        params![id, fire_at],
    )?;
    Ok(deleted > 0)
}

/// Forgets reminders that were sent before `before`. They're only kept for the snooze
/// buttons. Returns how many were removed.
pub fn purge_sent(conn: &Connection, before: i64) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM reminders WHERE sent_at < ?1", [before])
}

/// A user's pending reminders, soonest first.
pub fn list_pending(conn: &Connection, user_id: u64) -> rusqlite::Result<Vec<Summary>> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.id, r.channel_id, r.guild_id, r.message, r.fire_at,
                (SELECT count(*) FROM reminder_images i WHERE i.reminder_id = r.id), r.repeat
         FROM reminders r WHERE r.user_id = ?1 AND r.sent_at IS NULL
         ORDER BY r.fire_at",
    )?;
    stmt.query_map([user_id], |row| {
        Ok(Summary {
            id: row.get(0)?,
            channel_id: row.get(1)?,
            guild_id: row.get(2)?,
            message: row.get(3)?,
            fire_at: row.get(4)?,
            image_count: row.get(5)?,
            repeat: row.get(6)?,
        })
    })?
    .collect()
}

/// A user's pending reminders within a single `guild_id` (`None` = DMs only), soonest first.
/// Prevents private DM or other-server reminders from leaking into guild chat tools.
pub fn list_pending_in_scope(
    conn: &Connection,
    user_id: u64,
    guild_id: Option<u64>,
) -> rusqlite::Result<Vec<Summary>> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.id, r.channel_id, r.guild_id, r.message, r.fire_at,
                (SELECT count(*) FROM reminder_images i WHERE i.reminder_id = r.id), r.repeat
         FROM reminders r
         WHERE r.user_id = ?1 AND r.guild_id IS ?2 AND r.sent_at IS NULL
         ORDER BY r.fire_at",
    )?;
    stmt.query_map(params![user_id, guild_id], |row| {
        Ok(Summary {
            id: row.get(0)?,
            channel_id: row.get(1)?,
            guild_id: row.get(2)?,
            message: row.get(3)?,
            fire_at: row.get(4)?,
            image_count: row.get(5)?,
            repeat: row.get(6)?,
        })
    })?
    .collect()
}

pub fn stats(conn: &Connection) -> rusqlite::Result<Stats> {
    conn.query_row(
        "SELECT count(*) FILTER (WHERE sent_at IS NULL),
                count(*) FILTER (WHERE sent_at IS NULL AND attempts > 0),
                min(fire_at) FILTER (WHERE sent_at IS NULL),
                count(*) FILTER (WHERE sent_at IS NOT NULL)
         FROM reminders",
        [],
        |row| {
            Ok(Stats {
                pending: row.get(0)?,
                failing: row.get(1)?,
                next_fire_at: row.get(2)?,
                sent_this_week: row.get(3)?,
            })
        },
    )
}

fn reminder_from_row(row: &Row) -> rusqlite::Result<Reminder> {
    Ok(Reminder {
        id: row.get(0)?,
        user_id: row.get(1)?,
        channel_id: row.get(2)?,
        guild_id: row.get(3)?,
        message: row.get(4)?,
        fire_at: row.get(5)?,
        created_at: row.get(6)?,
        attempts: row.get(7)?,
        source_message_id: row.get(8)?,
        missing_images: row.get(9)?,
        images: Vec::new(),
        repeat: row.get(10)?,
    })
}

/// A reminder's pictures, in order.
pub fn images(conn: &Connection, reminder: i64) -> rusqlite::Result<Vec<Image>> {
    let mut stmt = conn.prepare_cached(
        "SELECT filename, data FROM reminder_images WHERE reminder_id = ?1 ORDER BY position",
    )?;
    stmt.query_map([reminder], |row| {
        Ok(Image {
            filename: row.get(0)?,
            data: row.get(1)?,
        })
    })?
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    fn conn() -> Connection {
        test_connection("reminders", MIGRATIONS)
    }

    fn new(user_id: u64, fire_at: i64) -> NewReminder {
        NewReminder {
            user_id,
            channel_id: 10,
            guild_id: Some(20),
            message: format!("at {fire_at}"),
            fire_at,
            created_at: 0,
            source_message_id: None,
            missing_images: 0,
            images: Vec::new(),
            repeat: None,
        }
    }

    #[test]
    fn add_and_get_with_images() {
        let mut conn = conn();
        let mut reminder = new(1, 100);
        reminder.images = vec![
            Image {
                filename: "a.png".into(),
                data: vec![1, 2],
            },
            Image {
                filename: "b.png".into(),
                data: vec![3],
            },
        ];
        reminder.source_message_id = Some(30);
        reminder.missing_images = 1;
        let id = add(&mut conn, &reminder).unwrap();
        let got = get(&conn, id).unwrap().unwrap();
        assert_eq!(got.images, reminder.images);
        assert_eq!(got.source_message_id, Some(30));
        assert_eq!(got.missing_images, 1);
        assert_eq!(got.guild_id, Some(20));
        assert_eq!(list_pending(&conn, 1).unwrap()[0].image_count, 2);
        // Due reminders come without their pictures; the sender loads them one by one.
        let due_now = due(&conn, 100).unwrap();
        assert!(due_now[0].images.is_empty());
        assert_eq!(images(&conn, id).unwrap(), reminder.images);
    }

    #[test]
    fn due_and_retry() {
        let mut conn = conn();
        let early = add(&mut conn, &new(1, 100)).unwrap();
        let late = add(&mut conn, &new(1, 200)).unwrap();

        assert_eq!(next_try_at(&conn).unwrap(), Some(100));
        assert!(due(&conn, 99).unwrap().is_empty());
        assert_eq!(due(&conn, 150).unwrap().len(), 1);

        // A failed send moves it back and counts the attempt.
        mark_failed(&conn, early, 100, 300).unwrap();
        assert_eq!(next_try_at(&conn).unwrap(), Some(200));
        assert_eq!(stats(&conn).unwrap().failing, 1);

        assert!(mark_sent(&conn, late, 200, 200).unwrap());
        let due_now = due(&conn, 300).unwrap();
        assert_eq!(due_now.len(), 1);
        assert_eq!(due_now[0].attempts, 1);
        assert_eq!(due_now[0].fire_at, 100);
    }

    #[test]
    fn delete_only_own_pending() {
        let mut conn = conn();
        let id = add(&mut conn, &new(1, 100)).unwrap();
        assert!(!delete_pending(&conn, id, 2).unwrap());
        assert!(delete_pending(&conn, id, 1).unwrap());
        assert!(get(&conn, id).unwrap().is_none());

        let sent = add(&mut conn, &new(1, 100)).unwrap();
        assert!(mark_sent(&conn, sent, 100, 100).unwrap());
        assert!(!delete_pending(&conn, sent, 1).unwrap());
    }

    #[test]
    fn edit_only_own_pending() {
        let mut conn = conn();
        let mut weekly = new(1, 100);
        weekly.repeat = Some("every monday at 9:00 UTC".into());
        weekly.images = vec![Image {
            filename: "a.png".into(),
            data: vec![1],
        }];
        let id = add(&mut conn, &weekly).unwrap();

        // Someone else's, or one that doesn't exist: nothing changes.
        assert!(!edit_pending_in_scope(&conn, id, 2, Some(20), Some("mine now"), None).unwrap());
        assert!(!edit_pending_in_scope(&conn, 999, 1, Some(20), Some("hello"), None).unwrap());

        // Only the text: the time, the repeat and the images stay.
        assert!(
            edit_pending_in_scope(&conn, id, 1, Some(20), Some("take out the trash"), None)
                .unwrap()
        );
        let got = get(&conn, id).unwrap().unwrap();
        assert_eq!(got.message, "take out the trash");
        assert_eq!(got.fire_at, 100);
        assert_eq!(got.repeat, weekly.repeat);
        assert_eq!(got.images, weekly.images);

        // A failing reminder with a new time: tried fresh at that time, with the new repeat.
        mark_failed(&conn, id, 100, 160).unwrap();
        let daily = Reschedule {
            fire_at: 500,
            repeat: Some("every day at 9:00 UTC".into()),
        };
        assert!(edit_pending_in_scope(&conn, id, 1, Some(20), None, Some(&daily)).unwrap());
        let got = get(&conn, id).unwrap().unwrap();
        assert_eq!(got.message, "take out the trash");
        assert_eq!((got.fire_at, got.attempts), (500, 0));
        assert_eq!(got.repeat, daily.repeat);
        assert_eq!(next_try_at(&conn).unwrap(), Some(500));

        // A one-off time ends the repeat.
        let once = Reschedule {
            fire_at: 400,
            repeat: None,
        };
        assert!(edit_pending_in_scope(&conn, id, 1, Some(20), None, Some(&once)).unwrap());
        assert_eq!(get(&conn, id).unwrap().unwrap().repeat, None);
        assert_eq!(next_try_at(&conn).unwrap(), Some(400));

        // A delivered reminder can't be edited (snooze it instead).
        assert!(mark_sent(&conn, id, 400, 400).unwrap());
        assert!(!edit_pending_in_scope(&conn, id, 1, Some(20), Some("too late"), None).unwrap());
    }

    #[test]
    fn snooze_only_once() {
        let mut conn = conn();
        let id = add(&mut conn, &new(1, 100)).unwrap();
        // Not delivered yet, or someone else's: nothing to snooze.
        assert!(!snooze(&conn, id, 1, 500).unwrap());
        assert!(mark_sent(&conn, id, 100, 100).unwrap());
        assert!(!snooze(&conn, id, 2, 500).unwrap());

        assert!(snooze(&conn, id, 1, 500).unwrap());
        assert!(!snooze(&conn, id, 1, 600).unwrap());
        assert_eq!(next_try_at(&conn).unwrap(), Some(500));
        assert_eq!(get(&conn, id).unwrap().unwrap().fire_at, 500);
    }

    #[test]
    fn recurring_reminders_keep_images_on_delivered_row_for_snooze() {
        let mut conn = conn();
        let mut weekly = new(1, 100);
        weekly.repeat = Some("every monday at 9:00 UTC".into());
        weekly.images = vec![Image {
            filename: "a.png".into(),
            data: vec![1, 2, 3],
        }];
        let id = add(&mut conn, &weekly).unwrap();
        let fired = get(&conn, id).unwrap().unwrap();
        assert!(mark_sent(&conn, id, 100, 100).unwrap());
        let next = repeat(&conn, &fired, 700).unwrap();

        let queued = get(&conn, next).unwrap().unwrap();
        assert_eq!(queued.fire_at, 700);
        assert_eq!(queued.images, fired.images);
        assert_eq!(queued.repeat, weekly.repeat);
        // Both the delivered row (for snoozing) and the next occurrence keep the images.
        assert_eq!(images(&conn, id).unwrap(), fired.images);
        let total_image_rows: i64 = conn
            .query_row("SELECT count(*) FROM reminder_images", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_image_rows, 2);

        let list = list_pending(&conn, 1).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].repeat, weekly.repeat);
        assert_eq!(list[0].image_count, 1);

        // Snoozing the delivered one brings it back once, as a one-off, with its images intact.
        assert!(snooze(&conn, id, 1, 300).unwrap());
        let snoozed = get(&conn, id).unwrap().unwrap();
        assert_eq!(snoozed.repeat, None);
        assert_eq!(snoozed.images, fired.images);

        // Once the delivered row is sent again and purged, the next occurrence's images survive.
        assert!(mark_sent(&conn, id, 300, 300).unwrap());
        assert_eq!(purge_sent(&conn, 400).unwrap(), 1);
        assert_eq!(images(&conn, next).unwrap(), fired.images);
    }

    #[test]
    fn scoped_queries_isolate_guilds_and_dms() {
        let mut conn = conn();
        let mut dm = new(1, 100);
        dm.guild_id = None;
        dm.message = "private dm".into();
        let dm_id = add(&mut conn, &dm).unwrap();

        let mut g1 = new(1, 200);
        g1.guild_id = Some(100);
        g1.message = "guild one".into();
        let g1_id = add(&mut conn, &g1).unwrap();

        let mut g2 = new(1, 300);
        g2.guild_id = Some(200);
        g2.message = "guild two".into();
        let g2_id = add(&mut conn, &g2).unwrap();

        assert_eq!(
            list_pending_in_scope(&conn, 1, None)
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            vec![dm_id]
        );
        assert_eq!(
            list_pending_in_scope(&conn, 1, Some(100))
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            vec![g1_id]
        );

        // Editing or cancelling across scopes is refused.
        assert!(!edit_pending_in_scope(&conn, dm_id, 1, Some(100), Some("leaked"), None).unwrap());
        assert!(!edit_pending_in_scope(&conn, g2_id, 1, Some(100), Some("leaked"), None).unwrap());
        assert!(!edit_pending_in_scope(&conn, g1_id, 1, None, Some("leaked"), None).unwrap());
        assert!(!delete_pending_in_scope(&conn, dm_id, 1, Some(100)).unwrap());
        assert!(!delete_pending_in_scope(&conn, g1_id, 1, None).unwrap());

        // Matching scope succeeds.
        assert!(edit_pending_in_scope(&conn, g1_id, 1, Some(100), Some("updated"), None).unwrap());
        assert_eq!(get(&conn, g1_id).unwrap().unwrap().message, "updated");
        assert!(delete_pending_in_scope(&conn, dm_id, 1, None).unwrap());
        assert!(get(&conn, dm_id).unwrap().is_none());
        assert!(get(&conn, g2_id).unwrap().is_some());
    }

    #[test]
    fn live_message_and_repeat_sees_in_flight_text_edit() {
        let mut conn = conn();
        let mut weekly = new(1, 100);
        weekly.message = "old text".into();
        weekly.repeat = Some("every day at 9:00 UTC".into());
        let id = add(&mut conn, &weekly).unwrap();

        // Simulate an in-flight text-only edit (fire_at unchanged).
        assert!(edit_pending_in_scope(&conn, id, 1, Some(20), Some("new text"), None).unwrap());
        assert!(mark_sent(&conn, id, 100, 100).unwrap());
        let (msg, rep) = live_message_and_repeat(&conn, id).unwrap().unwrap();
        assert_eq!(msg, "new text");
        assert_eq!(rep.as_deref(), Some("every day at 9:00 UTC"));
    }

    #[test]
    fn owner_lookup_is_metadata_only() {
        let mut conn = conn();
        let mut reminder = new(42, 100);
        reminder.images = vec![Image {
            filename: "big.png".into(),
            data: vec![9; 1024],
        }];
        let id = add(&mut conn, &reminder).unwrap();
        assert_eq!(owner(&conn, id).unwrap(), Some(42));
        assert_eq!(owner(&conn, 9999).unwrap(), None);
    }

    #[test]
    fn mark_sent_and_delete_pending_at_guard_cancel_and_edit_races() {
        let mut conn = conn();
        // Cancelled while delivery was in flight: mark_sent returns false.
        let cancelled_id = add(&mut conn, &new(1, 100)).unwrap();
        assert!(delete_pending(&conn, cancelled_id, 1).unwrap());
        assert!(!mark_sent(&conn, cancelled_id, 100, 100).unwrap());
        assert!(!delete_pending_at(&conn, cancelled_id, 100).unwrap());

        // Edited to a new fire_at while delivery was in flight: mark_sent, mark_failed,
        // and delete_pending_at with the old fire_at all leave the edited row untouched.
        let edited_id = add(&mut conn, &new(1, 100)).unwrap();
        let rescheduled = Reschedule {
            fire_at: 500,
            repeat: None,
        };
        assert!(
            edit_pending_in_scope(&conn, edited_id, 1, Some(20), None, Some(&rescheduled)).unwrap()
        );
        assert!(!mark_sent(&conn, edited_id, 100, 100).unwrap());
        assert!(!delete_pending_at(&conn, edited_id, 100).unwrap());
        mark_failed(&conn, edited_id, 100, 200).unwrap();
        let got = get(&conn, edited_id).unwrap().unwrap();
        assert_eq!(got.fire_at, 500);
        assert_eq!(got.attempts, 0);
        assert_eq!(next_try_at(&conn).unwrap(), Some(500));

        // Matching fire_at deletes cleanly.
        assert!(delete_pending_at(&conn, edited_id, 500).unwrap());
        assert!(get(&conn, edited_id).unwrap().is_none());
    }

    #[test]
    fn purge_removes_images_too() {
        let mut conn = conn();
        let mut reminder = new(1, 100);
        reminder.images = vec![Image {
            filename: "a.png".into(),
            data: vec![1],
        }];
        let id = add(&mut conn, &reminder).unwrap();
        assert!(mark_sent(&conn, id, 100, 100).unwrap());
        assert_eq!(purge_sent(&conn, 50).unwrap(), 0);
        assert_eq!(purge_sent(&conn, 150).unwrap(), 1);
        let images: i64 = conn
            .query_row("SELECT count(*) FROM reminder_images", [], |r| r.get(0))
            .unwrap();
        assert_eq!(images, 0);
    }

    #[test]
    fn list_and_stats() {
        let mut conn = conn();
        add(&mut conn, &new(1, 300)).unwrap();
        add(&mut conn, &new(1, 100)).unwrap();
        add(&mut conn, &new(2, 50)).unwrap();
        let list = list_pending(&conn, 1).unwrap();
        assert_eq!(
            list.iter().map(|s| s.fire_at).collect::<Vec<_>>(),
            [100, 300]
        );
        assert_eq!(
            stats(&conn).unwrap(),
            Stats {
                pending: 3,
                failing: 0,
                next_fire_at: Some(50),
                sent_this_week: 0,
            }
        );
    }
}
