//! Numbers the status picture draws as graphs, saved every 15 minutes.
//!
//! Each sample is a name ("latency_ms", "spend:openai", "stat:reminders:Pending"), a time
//! and a number, in `control_panel_samples`. Samples older than [`KEEP_DAYS`] are deleted,
//! so the table stays small: about 100 rows per name per day.

use std::collections::HashMap;

use rusqlite::{Connection, params};

/// Seconds between samples.
pub const EVERY_SECS: i64 = 15 * 60;
/// Days of samples kept: enough for a whole month of spend.
const KEEP_DAYS: i64 = 32;

// The names of the samples that aren't a feature's stat.
pub const LATENCY: &str = "latency_ms";
pub const MEMORY: &str = "memory_mb";
pub const DATABASE: &str = "database_mb";
/// What starts the names of the spend samples.
const SPEND_PREFIX: &str = "spend:";

/// The name for a provider's spend this month so far, in USD, like "spend:claude".
pub fn spend_key(provider: &str) -> String {
    format!("{SPEND_PREFIX}{provider}")
}

/// The name for a feature's stat, like "stat:reminders:Pending".
pub fn stat_key(feature: &str, stat: &str) -> String {
    format!("stat:{feature}:{stat}")
}

/// Samples per name, oldest first: `(unix seconds, value)`.
pub type History = HashMap<String, Vec<(i64, f64)>>;

/// Saves one sample per name at `at` inside one transaction (skipping non-finite numbers),
/// and deletes old ones.
pub fn record(conn: &mut Connection, at: i64, values: &[(String, f64)]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO control_panel_samples (name, at, value) VALUES (?1, ?2, ?3)",
        )?;
        for (name, value) in values {
            if value.is_finite() {
                insert.execute(params![name, at, value])?;
            }
        }
    }
    tx.execute(
        "DELETE FROM control_panel_samples WHERE at < ?1",
        [at - KEEP_DAYS * 86_400],
    )?;
    tx.commit()?;
    Ok(())
}

/// What the graphs need: every sample of the last 7 days (the system tiles show a day,
/// the feature cards a week), and every provider's spend samples since `month_start` for
/// the spend graphs. Loading a whole month of everything every minute would be wasted work.
pub fn load_for_graphs(conn: &Connection, now: i64, month_start: i64) -> rusqlite::Result<History> {
    let mut history = load(conn, now - 7 * 86_400)?;
    let mut statement = conn.prepare_cached(
        "SELECT name, at, value FROM control_panel_samples
         WHERE name >= 'spend:' AND name < 'spend;' AND at >= ?1 ORDER BY name, at",
    )?;
    let rows = statement.query_map([month_start], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    let mut spend = History::new();
    for row in rows {
        let (name, at, value) = row?;
        if value.is_finite() {
            spend.entry(name).or_default().push((at, value));
        }
    }
    // The month's samples include the week's, so they replace them.
    history.extend(spend);
    Ok(history)
}

/// Every sample since `since`.
pub fn load(conn: &Connection, since: i64) -> rusqlite::Result<History> {
    let mut statement = conn.prepare_cached(
        "SELECT name, at, value FROM control_panel_samples WHERE at >= ?1 ORDER BY at",
    )?;
    let rows = statement.query_map([since], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    let mut history = History::new();
    for row in rows {
        let (name, at, value) = row?;
        if value.is_finite() {
            history.entry(name).or_default().push((at, value));
        }
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;
    use crate::features::control_panel::status::MIGRATIONS;

    #[test]
    fn saves_loads_and_forgets() {
        let mut conn = test_connection("control_panel", MIGRATIONS);
        let day = 86_400;
        record(
            &mut conn,
            0,
            &[
                ("a".into(), 1.0),
                ("b".into(), 5.0),
                ("bad_nan".into(), f64::NAN),
                ("bad_inf".into(), f64::INFINITY),
            ],
        )
        .unwrap();
        record(&mut conn, 10 * day, &[("a".into(), 2.0)]).unwrap();
        let history = load(&conn, 0).unwrap();
        assert_eq!(history["a"], vec![(0, 1.0), (10 * day, 2.0)]);
        assert_eq!(history["b"], vec![(0, 5.0)]);
        assert!(!history.contains_key("bad_nan"));
        assert!(!history.contains_key("bad_inf"));
        assert_eq!(load(&conn, 1).unwrap()["a"], vec![(10 * day, 2.0)]);
        // A sample more than 32 days later deletes the first ones.
        record(&mut conn, 40 * day, &[("a".into(), 3.0)]).unwrap();
        let history = load(&conn, 0).unwrap();
        assert_eq!(history["a"], vec![(10 * day, 2.0), (40 * day, 3.0)]);
        assert!(!history.contains_key("b"));
    }

    #[test]
    fn loads_a_week_of_everything_and_the_month_of_spend() {
        let mut conn = test_connection("control_panel", MIGRATIONS);
        let day = 86_400;
        let now = 30 * day;
        let (claude, openai) = (spend_key("claude"), spend_key("openai"));
        for at in [10 * day, 20 * day, 29 * day] {
            let values = [
                ("a".into(), 1.0),
                (claude.clone(), 2.0),
                (openai.clone(), 3.0),
            ];
            record(&mut conn, at, &values).unwrap();
        }
        // The month started on day 15: spend from then, the rest only from day 23.
        let history = load_for_graphs(&conn, now, 15 * day).unwrap();
        assert_eq!(history["a"], vec![(29 * day, 1.0)]);
        assert_eq!(history[&claude], vec![(20 * day, 2.0), (29 * day, 2.0)]);
        assert_eq!(history[&openai], vec![(20 * day, 3.0), (29 * day, 3.0)]);
        // A month that started less than a week ago still gets its spend.
        let history = load_for_graphs(&conn, now, 28 * day).unwrap();
        assert_eq!(history[&claude], vec![(29 * day, 2.0)]);
    }

    #[test]
    fn migration_creates_samples_at_index() {
        let conn = test_connection("control_panel", MIGRATIONS);
        let exists: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_control_panel_samples_at'
                   AND tbl_name = 'control_panel_samples'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
    }

    #[test]
    fn explain_query_plan_avoids_full_scans_on_samples() {
        let mut conn = test_connection("control_panel", MIGRATIONS);
        let mut values = Vec::new();
        for i in 0..50 {
            values.push(("stat:chat:Answers".into(), i as f64));
            values.push((spend_key("claude"), i as f64));
            record(&mut conn, i * EVERY_SECS, &values).unwrap();
            values.clear();
        }
        conn.execute_batch("ANALYZE;").unwrap();

        for (label, sql) in [
            (
                "load",
                "EXPLAIN QUERY PLAN SELECT name, at, value FROM control_panel_samples WHERE at >= 100 ORDER BY at",
            ),
            (
                "load_for_graphs_spend",
                "EXPLAIN QUERY PLAN SELECT name, at, value FROM control_panel_samples WHERE name >= 'spend:' AND name < 'spend;' AND at >= 100 ORDER BY name, at",
            ),
        ] {
            let mut stmt = conn.prepare(sql).unwrap();
            let details: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let joined = details.join(" | ");
            assert!(
                !joined.contains("SCAN "),
                "[{label}] unexpected full table SCAN in plan: {joined}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE FOR ORDER BY"),
                "[{label}] unexpected temp B-tree sort in plan: {joined}"
            );
        }
    }
}
