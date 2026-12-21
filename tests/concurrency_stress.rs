//! Multi-task SQLite & in-memory concurrency stress tests (Wave 5).
//!
//! All tests in this binary use in-memory SQLite, Tokio barriers, and local Unix domain
//! sockets so they run cleanly offline inside the sandbox.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::Barrier;
use vivy::core::db::Db;
use vivy::features;
use vivy::features::cards::store::{self as card_store, CardKind, NewCard, ToggleOutcome};
use vivy::features::memory::{folder as mem_folder, store as mem_store};
use vivy::features::reminders::store::{self as rem_store, NewReminder, Reschedule};
use vivy::features::routines::store::{self as routine_store, AddOutcome, NewTask, ResumeOutcome};
use vivy::features::snails::index::MessageTracker;
use vivy::util::sandbox::{DaemonResponse, SandboxClient, WorkspaceAction, WorkspaceRequest};
use vivy::util::sandbox_proto::{read_frame, write_frame};

async fn migrated_db() -> Db {
    let db = Db::open_in_memory().await.unwrap();
    let feats = features::all();
    db.call(move |conn| {
        vivy::migrate_all(conn, &feats)?;
        Ok(())
    })
    .await
    .unwrap();
    db
}

#[tokio::test]
async fn routines_concurrent_add_resume_and_daily_budget_never_exceed_limits() {
    let db = migrated_db().await;
    let barrier = Arc::new(Barrier::new(16));
    let mut handles = Vec::new();

    for i in 0..16 {
        let db = db.clone();
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            let new = NewTask {
                guild_id: Some(100),
                channel_id: 200,
                user_id: 42,
                prompt: format!("check feed #{i}"),
                only_if_triggered: false,
                schedule_text: "every hour".into(),
                repeat_rule: Some("every 1 hour UTC".into()),
                tz: "UTC".into(),
                next_run_at: 2_000_000_000 + i,
                max_runs: None,
                created_at: 1_900_000_000,
                watch_url: None,
                watch_etag: None,
                watch_last_modified: None,
                watch_hash: None,
                watch_snippet: None,
            };
            db.call(move |conn| Ok(routine_store::add_if_under_limit(conn, &new, 5, 8)?))
                .await
                .unwrap()
        }));
    }

    let mut added_ids = Vec::new();
    for h in handles {
        if let AddOutcome::Added(id) = h.await.unwrap() {
            added_ids.push(id);
        }
    }
    assert_eq!(added_ids.len(), 5, "active cap of 5 must never be exceeded");

    // Pause all 5, then race 5 concurrent resumes with max_active = 3.
    for &id in &added_ids {
        db.call(move |conn| Ok(routine_store::pause(conn, id)?))
            .await
            .unwrap();
    }
    let resume_barrier = Arc::new(Barrier::new(added_ids.len()));
    let mut r_handles = Vec::new();
    for &id in &added_ids {
        let db = db.clone();
        let b = Arc::clone(&resume_barrier);
        r_handles.push(tokio::spawn(async move {
            b.wait().await;
            db.call(move |conn| Ok(routine_store::resume_if_under_limit(conn, id, 42, None, 3)?))
                .await
                .unwrap()
        }));
    }
    let mut resumed = 0usize;
    for h in r_handles {
        if matches!(h.await.unwrap(), ResumeOutcome::Resumed) {
            resumed += 1;
        }
    }
    assert_eq!(
        resumed, 3,
        "concurrent resumes must not exceed max_active=3"
    );

    // Race 12 concurrent daily budget reservations with max_runs_per_day = 4.
    let task_id = added_ids[0];
    let budget_barrier = Arc::new(Barrier::new(12));
    let mut b_handles = Vec::new();
    for i in 0..12 {
        let db = db.clone();
        let b = Arc::clone(&budget_barrier);
        b_handles.push(tokio::spawn(async move {
            b.wait().await;
            db.call(move |conn| {
                Ok(routine_store::reserve_run_slot(
                    conn,
                    task_id,
                    "guild:100",
                    1_900_000_000 + i,
                    1_900_000_000,
                    4,
                )?)
            })
            .await
            .unwrap()
        }));
    }
    let mut granted = 0usize;
    for h in b_handles {
        if h.await.unwrap().is_some() {
            granted += 1;
        }
    }
    assert_eq!(
        granted, 4,
        "daily run budget cap must be exact under concurrency"
    );
}

#[tokio::test]
async fn cards_concurrent_capacity_checklist_close_and_scope_isolation() {
    let db = migrated_db().await;

    // 1. RSVP with capacity = 3 raced by 16 distinct users.
    let rsvp_id = db
        .call(|conn| {
            Ok(card_store::create_card(
                conn,
                &NewCard {
                    guild_id: Some(10),
                    channel_id: 20,
                    creator_id: 1,
                    kind: CardKind::Rsvp,
                    title: "Raid Night".into(),
                    description: None,
                    options: vec!["Going".into(), "Maybe".into(), "Can't make it".into()],
                    multi_select: false,
                    anonymous: false,
                    max_per_option: Some(3),
                    created_at: 1_900_000_000,
                },
            )?)
        })
        .await
        .unwrap();
    db.call(move |conn| Ok(card_store::set_message_id(conn, rsvp_id, 555)?))
        .await
        .unwrap();

    let barrier = Arc::new(Barrier::new(16));
    let mut handles = Vec::new();
    for u in 100..116u64 {
        let db = db.clone();
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            db.call(move |conn| {
                Ok(card_store::apply_option_click(
                    conn,
                    rsvp_id,
                    Some(10),
                    20,
                    Some(555),
                    0,
                    u,
                    &format!("User{u}"),
                    false,
                    1_900_000_010,
                )?)
            })
            .await
            .unwrap()
        }));
    }
    let mut full_rejects = 0usize;
    for h in handles {
        if matches!(h.await.unwrap(), ToggleOutcome::OptionFull { .. }) {
            full_rejects += 1;
        }
    }
    let view = db
        .call(move |conn| Ok(card_store::get_card_view(conn, rsvp_id)?))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.responses.len(), 3, "RSVP Going capacity=3 must hold");
    assert_eq!(full_rejects, 13);

    // Cross-guild / cross-channel / wrong-message attempts must fail closed as NotFound.
    let spoofed = db
        .call(move |conn| {
            Ok(card_store::apply_option_click(
                conn,
                rsvp_id,
                Some(999),
                20,
                Some(555),
                1,
                500,
                "Attacker",
                false,
                1_900_000_020,
            )?)
        })
        .await
        .unwrap();
    assert!(matches!(spoofed, ToggleOutcome::NotFound));

    // 2. Checklist item raced by 12 users: exactly 1 claimant wins.
    let list_id = db
        .call(|conn| {
            Ok(card_store::create_card(
                conn,
                &NewCard {
                    guild_id: Some(10),
                    channel_id: 20,
                    creator_id: 1,
                    kind: CardKind::Checklist,
                    title: "Chores".into(),
                    description: None,
                    options: vec!["Bring snacks".into()],
                    multi_select: false,
                    anonymous: false,
                    max_per_option: None,
                    created_at: 1_900_000_000,
                },
            )?)
        })
        .await
        .unwrap();
    let b2 = Arc::new(Barrier::new(12));
    let mut c_handles = Vec::new();
    for u in 200..212u64 {
        let db = db.clone();
        let b = Arc::clone(&b2);
        c_handles.push(tokio::spawn(async move {
            b.wait().await;
            db.call(move |conn| {
                Ok(card_store::apply_option_click(
                    conn,
                    list_id,
                    Some(10),
                    20,
                    None,
                    0,
                    u,
                    &format!("User{u}"),
                    false,
                    1_900_000_010,
                )?)
            })
            .await
            .unwrap()
        }));
    }
    let mut claimed_other = 0usize;
    for h in c_handles {
        if matches!(h.await.unwrap(), ToggleOutcome::ClaimedByOther { .. }) {
            claimed_other += 1;
        }
    }
    let lview = db
        .call(move |conn| Ok(card_store::get_card_view(conn, list_id)?))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        lview.responses.len(),
        1,
        "checklist item must have at most 1 claimant"
    );
    assert_eq!(claimed_other, 11);
}

#[tokio::test]
async fn reminders_concurrent_edit_vs_fire_and_delete() {
    let db = migrated_db().await;
    let id = db
        .call(|conn| {
            Ok(rem_store::add(
                conn,
                &NewReminder {
                    guild_id: Some(10),
                    channel_id: 20,
                    user_id: 42,
                    message: "take meds".into(),
                    fire_at: 1_900_000_100,
                    repeat: None,
                    created_at: 1_900_000_000,
                    images: Vec::new(),
                    missing_images: 0,
                    source_message_id: None,
                },
            )?)
        })
        .await
        .unwrap();

    // Race `mark_sent` at fire_at=1_900_000_100 against an edit moving fire_at to 1_900_000_500.
    let barrier = Arc::new(Barrier::new(2));
    let db1 = db.clone();
    let b1 = Arc::clone(&barrier);
    let h_fire = tokio::spawn(async move {
        b1.wait().await;
        db1.call(move |conn| {
            Ok(rem_store::mark_sent(
                conn,
                id,
                1_900_000_100,
                1_900_000_101,
            )?)
        })
        .await
        .unwrap()
    });
    let db2 = db.clone();
    let b2 = Arc::clone(&barrier);
    let h_edit = tokio::spawn(async move {
        b2.wait().await;
        db2.call(move |conn| {
            let resched = Reschedule {
                fire_at: 1_900_000_500,
                repeat: None,
            };
            Ok(rem_store::edit_pending_in_scope(
                conn,
                id,
                42,
                Some(10),
                Some("take meds (edited)"),
                Some(&resched),
            )?)
        })
        .await
        .unwrap()
    });

    let fired = h_fire.await.unwrap();
    let edited = h_edit.await.unwrap();
    // Exactly one of the two transitions must win; never both!
    assert_ne!(
        fired, edited,
        "mark_sent and edit_pending_in_scope must be mutually exclusive (fired={fired}, edited={edited})"
    );
}

#[tokio::test]
async fn snails_message_tracker_interleaved_races_and_poison_survival() {
    let tracker = Arc::new(MessageTracker::default());
    let msg_id = 99_999u64;

    // 1. Interleave 16 concurrent sync starts + a delete mid-flight.
    let barrier = Arc::new(Barrier::new(17));
    let mut handles = Vec::new();
    for _ in 0..16 {
        let t = Arc::clone(&tracker);
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            if let Some(guard) = t.begin_sync(msg_id) {
                tokio::task::yield_now().await;
                let _ = guard.is_current();
                drop(guard);
            }
        }));
    }
    {
        let t = Arc::clone(&tracker);
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            t.mark_deleted(msg_id);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    // Once deleted, no further syncs can start or resurrect the message.
    assert!(tracker.begin_sync(msg_id).is_none());
    assert!(!tracker.is_in_flight(msg_id));
}

#[tokio::test]
async fn memory_folder_limits_enforce_bytes_not_chars() {
    // 3,000 CJK chars = 9,000 UTF-8 bytes (> MAX_FILE = 8,192), even though < 4,000 modal chars!
    let mut before = BTreeMap::new();
    before.insert("/memories/users/42/about.md".to_string(), "old".to_string());
    let mut after = before.clone();
    after.insert("/memories/users/42/about.md".to_string(), "桜".repeat(3000));
    assert!(
        mem_folder::check_limits(&before, &after).is_err(),
        "9,000-byte UTF-8 file must be rejected by folder::check_limits"
    );

    // Valid edit saves cleanly inside SQLite.
    let db = migrated_db().await;
    db.call(|conn| {
        let mut a = BTreeMap::new();
        a.insert(
            "/memories/users/42/about.md".to_string(),
            "hello".to_string(),
        );
        let changed = mem_store::save(conn, "guild:1", &BTreeMap::new(), &a, 42, 1000)?;
        assert_eq!(changed, 1);
        let loaded = mem_store::load(conn, "guild:1")?;
        assert_eq!(
            loaded
                .get("/memories/users/42/about.md")
                .map(String::as_str),
            Some("hello")
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_client_surfaces_early_daemon_error_and_respects_timeouts() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let sock_path = tmp.path().join("mock-sandbox.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();

    // Mock daemon rejects Write immediately with `DaemonResponse::Error` before draining body.
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _req: vivy::util::sandbox::DaemonRequest = read_frame(&mut stream).await.unwrap();
        write_frame(
            &mut stream,
            &DaemonResponse::Error {
                message: "workspace quota exceeded (mock)".to_string(),
            },
        )
        .await
        .unwrap();
        let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;
    });

    let client = SandboxClient::from_config(Some(sock_path.to_str().unwrap()));
    let big_payload = vec![0x41u8; 2 * 1024 * 1024];
    let err = client
        .write_workspace_file("guild_1", "voice/out.mp3", &big_payload)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("workspace quota exceeded (mock)"),
        "expected daemon error to surface instead of BrokenPipe, got: {msg}"
    );
    server.await.unwrap();

    // Also verify stalled daemon times out `health()` cleanly within ~5s.
    let sock_stall = tmp.path().join("stall-sandbox.sock");
    let stall_listener = tokio::net::UnixListener::bind(&sock_stall).unwrap();
    let _stall_server = tokio::spawn(async move {
        if let Ok((_stream, _)) = stall_listener.accept().await {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
    let stall_client = SandboxClient::from_config(Some(sock_stall.to_str().unwrap()));
    let health_res = stall_client.health().await;
    assert!(health_res.is_err());
    assert!(
        format!("{:#}", health_res.unwrap_err()).contains("timed out"),
        "stalled health() must time out cleanly"
    );

    // Ensure `WorkspaceRequest` + `WorkspaceAction::Usage` compiles and errors cleanly on missing sock.
    let dead_client =
        SandboxClient::from_config(Some(tmp.path().join("missing.sock").to_str().unwrap()));
    assert!(
        dead_client
            .workspace(WorkspaceRequest {
                workspace_id: "guild_1".into(),
                action: WorkspaceAction::Usage,
                request_id: None,
            })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn db_read_pool_vs_writer_concurrent_wal_stress() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("wal_stress.db");
    let db = Db::open(db_path.to_str().unwrap()).await.unwrap();
    let feats = features::all();
    db.call(move |conn| {
        vivy::migrate_all(conn, &feats)?;
        let mut init = BTreeMap::new();
        init.insert("/memories/seed.md".to_string(), "initial note".to_string());
        mem_store::save(conn, "server:1", &BTreeMap::new(), &init, 1, 100)?;
        Ok(())
    })
    .await
    .unwrap();

    // 8 concurrent readers via Db::read (3 RO WAL pool connections) + 4 concurrent writers via Db::call.
    let barrier = Arc::new(Barrier::new(12));
    let mut handles = Vec::new();

    for r in 0..8usize {
        let db = db.clone();
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            for step in 0..30usize {
                let count = db
                    .read(move |conn| {
                        let n = mem_store::count_files(conn, "server:1")?;
                        let one = mem_store::load_one(conn, "server:1", "/memories/seed.md")?;
                        assert!(one.is_some(), "reader {r} step {step} lost seed file");
                        Ok(n)
                    })
                    .await
                    .unwrap();
                assert!(count >= 1);
            }
        }));
    }

    for w in 0..4usize {
        let db = db.clone();
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            for step in 0..30usize {
                db.call(move |conn| {
                    conn.execute(
                        "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                         VALUES (NULL, 'assistant', ?1, 200, '[]', ?2)",
                        rusqlite::params![1000 + w as i64, 1_700_000_000 + step as i64],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let stats = db.stats_snapshot();
    assert!(
        stats.reads >= 240,
        "expected >= 240 pooled reads, got {}",
        stats.reads
    );
    assert!(
        stats.writes >= 120,
        "expected >= 120 serialized writes, got {}",
        stats.writes
    );
    assert!(stats.sample_count > 0);

    let health = db.health_snapshot(db.path()).await.unwrap();
    assert_eq!(health.journal_mode.to_ascii_lowercase(), "wal");
    assert!(health.main_bytes > 0);
    assert!(health.page_count > 0);
    assert!(
        !health.top_tables.is_empty(),
        "expected non-empty dbstat top_tables"
    );
    assert!(health.latency.reads >= stats.reads);

    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn db_compact_offline_rewrites_4kb_fragmented_db_to_16kb_incremental_vacuum_with_row_parity()
{
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy_4kb.db");

    let expected_turns: usize;
    let expected_memories: Vec<(String, String)>;
    {
        let mut conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA auto_vacuum = NONE;
             PRAGMA journal_mode = WAL;",
        )
        .unwrap();
        let feats = features::all();
        vivy::migrate_all(&mut conn, &feats).unwrap();

        // Populate enough 2.5 KiB rows (~5 MB+) to span >1,300 4 KB pages, then delete 90%
        // so `before_bytes` reflects genuine fragmentation bloat well above 16 KB empty table overhead.
        let payload = serde_json::to_string(&vec![serde_json::json!({
            "type": "text",
            "text": "x".repeat(2500)
        })])
        .unwrap();
        {
            let tx = conn.transaction().unwrap();
            for i in 0..2000i64 {
                tx.execute(
                    "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                     VALUES (NULL, 'assistant', 1, 10, ?1, ?2)",
                    rusqlite::params![payload, 1_700_000_000 + i],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let mut mem = BTreeMap::new();
        mem.insert("/memories/server/culture.md".into(), "cozy guild".into());
        mem.insert("/memories/users/42/about.md".into(), "likes tea".into());
        mem_store::save(&conn, "server:10", &BTreeMap::new(), &mem, 42, 1000).unwrap();

        conn.execute("DELETE FROM chat_turns WHERE id <= 1800", [])
            .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        expected_turns = conn
            .query_row("SELECT count(*) FROM chat_turns", [], |r| r.get(0))
            .unwrap();
        assert_eq!(expected_turns, 200);
        expected_memories = mem_store::load(&conn, "server:10")
            .unwrap()
            .into_iter()
            .collect();

        let page_size: u64 = conn
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        let auto_vacuum: u64 = conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        let freelist: u64 = conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap();
        assert_eq!(page_size, 4096);
        assert_eq!(auto_vacuum, 0);
        assert!(
            freelist > 0,
            "expected non-zero freelist after bulk deletes"
        );
    }

    let report = Db::compact_offline(&db_path).unwrap();
    assert_eq!(report.before_page_size, 4096);
    assert!(report.before_freelist > 0);
    assert_eq!(report.after_page_size, 16384);
    assert_eq!(report.auto_vacuum, 2);
    assert_eq!(report.after_freelist, 0);
    assert!(
        report.after_bytes < report.before_bytes,
        "expected compacted DB ({}) < before ({})",
        report.after_bytes,
        report.before_bytes
    );

    // Reopen through Db::open and verify 100% row parity + WAL mode.
    let db = Db::open(db_path.to_str().unwrap()).await.unwrap();
    let (turns, memories, mode) = db
        .read(|conn| {
            let turns: usize =
                conn.query_row("SELECT count(*) FROM chat_turns", [], |r| r.get(0))?;
            let memories: Vec<(String, String)> =
                mem_store::load(conn, "server:10")?.into_iter().collect();
            let mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
            Ok((turns, memories, mode))
        })
        .await
        .unwrap();
    assert_eq!(turns, expected_turns);
    assert_eq!(memories, expected_memories);
    assert_eq!(mode.to_ascii_lowercase(), "wal");
}

#[test]
fn explain_query_plan_verifies_indexed_access_on_all_hot_paths() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let feats = features::all();
    vivy::migrate_all(&mut conn, &feats).unwrap();

    // Seed representative rows across tables so SQLite planner runs realistic plans.
    conn.execute_batch(
        "INSERT INTO chat_turns (id, parent_id, role, author_id, channel_id, content_json, native_json, created_at)
         VALUES (1, NULL, 'user', 1, 10, '[]', NULL, 100),
                (2, 1, 'assistant', 2, 10, '[]', '[]', 101);
         INSERT INTO chat_emoji (emoji_id, guild_id, name, description) VALUES (1, 10, 'pog', 'wow');
         INSERT INTO memory_files (scope, path, content, updated_at, updated_by)
         VALUES ('server:10', '/memories/a.md', 'hello', 100, 1);
         INSERT INTO memory_changes (id, scope, path, at, user_id, before, after)
         VALUES (1, 'server:10', '/memories/a.md', 100, 1, NULL, 'hello');
         INSERT INTO memory_embeddings (scope, path, chunk_idx, chunk_text, content_hash, model, dims, vector, updated_at)
         VALUES ('server:10', '/memories/a.md', 0, 'hello', 'h1', 'gemini-embedding-001', 1, X'0000803f', 100);
         INSERT INTO cards_cards (id, guild_id, channel_id, creator_id, kind, title, options_json, state_json, closed, created_at)
         VALUES (1, 10, 20, 1, 'poll', 'T', '[\"A\"]', '{}', 0, 100),
                (2, NULL, 20, 1, 'poll', 'DM', '[\"A\"]', '{}', 0, 101);
         INSERT INTO cards_responses (card_id, option_idx, user_id, user_name, updated_at)
         VALUES (1, 0, 1, 'Alice', 100);
         INSERT INTO snail_messages (message_id, guild_id, channel_id, author_id) VALUES (1, 10, 20, 1);
         INSERT INTO snail_pictures (message_id, position, guild_id, aspect, hash0, source)
         VALUES (1, 0, 10, 1.0, zeroblob(32), 'cdn/a.png');
         INSERT INTO snail_picture_crops (message_id, position, guild_id, aspect, crops)
         VALUES (1, 0, 10, 1.0, zeroblob(64));
         INSERT INTO snail_crawl (channel_id, guild_id, name) VALUES (20, 10, 'general');
         INSERT INTO snail_failures (message_id, source, position, guild_id, channel_id, author_id, host, error, first_failed, last_tried, next_try, attempts)
         VALUES (2, 's', 0, 10, 20, 1, 'cdn', 'err', 100, 100, 200, 1);
         INSERT INTO music_tracks (id, guild_id, channel_id, user_id, interaction_id, model, prompt, usd, at, filename)
         VALUES (1, 10, 20, 1, 'int_1', 'lyria-4', 'lofi', 0.1, 100, 'Song.mp3');
         INSERT INTO wheel_seasons (id, guild_id, started_at) VALUES (1, 10, 100);
         INSERT INTO wheel_rounds (id, season_id, number) VALUES (1, 1, 1);
         INSERT INTO wheel_claims (round_id, user_id) VALUES (1, 1);
         INSERT INTO wheel_bets (round_id, by_id, on_id, amount) VALUES (1, 1, 1, 5);
         INSERT INTO games_hunger_games (id, guild_id, channel_id, winner_id, rounds, at) VALUES (1, 10, 20, 1, 2, 100);
         INSERT INTO games_hunger_kills (game_id, killer_id, victim_id, weapon, place_id, octagon) VALUES (1, 2, 3, 'bow', 20, 0);
         INSERT INTO claude_uploads (content, file_id, expires_at) VALUES ('k1', 'file_1', 1000);",
    )
    .unwrap();

    let explain = |label: &str,
                   sql: &str,
                   forbidden_tables: &[&str],
                   forbid_temp_order_by: bool| {
        let eqp_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = conn.prepare(&eqp_sql).unwrap_or_else(|e| {
            panic!("[{label}] failed to prepare EXPLAIN QUERY PLAN: {e}\nSQL: {sql}");
        });
        let details: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined = details.join(" | ");
        for tbl in forbidden_tables {
            let scan_pat = format!("SCAN {tbl}");
            assert!(
                !joined.contains(&scan_pat),
                "[{label}] unintended `{scan_pat}` in plan: {joined}\nSQL: {sql}"
            );
        }
        if forbid_temp_order_by {
            assert!(
                !joined.contains("USE TEMP B-TREE FOR ORDER BY"),
                "[{label}] unintended `USE TEMP B-TREE FOR ORDER BY` in plan: {joined}\nSQL: {sql}"
            );
        }
        assert!(
            joined.contains("SEARCH ")
                || joined.contains("USING INDEX")
                || joined.contains("USING COVERING INDEX")
                || joined.contains("USING INTEGER PRIMARY KEY"),
            "[{label}] expected indexed SEARCH in plan: {joined}\nSQL: {sql}"
        );
    };

    // chat_turns: answers, recent_answers (channel + global), forget_old_rounds, chain CTE
    explain(
        "chat_turns.answers",
        "SELECT count(*) FROM chat_turns WHERE role = 'assistant'",
        &["chat_turns"],
        true,
    );
    explain(
        "chat_turns.recent_answers_channel",
        "SELECT id, parent_id, author_id, channel_id, content_json, provider, started_at, error, created_at FROM chat_turns WHERE channel_id = 10 AND role = 'assistant' AND id < 99 ORDER BY id DESC LIMIT 10",
        &["chat_turns"],
        true,
    );
    explain(
        "chat_turns.recent_answers_global",
        "SELECT id, parent_id, author_id, channel_id, content_json, provider, started_at, error, created_at FROM chat_turns WHERE role = 'assistant' AND id < 99 ORDER BY id DESC LIMIT 10",
        &["chat_turns"],
        true,
    );
    explain(
        "chat_turns.forget_old_rounds",
        "UPDATE chat_turns SET native_json = NULL WHERE native_json IS NOT NULL AND created_at < 200",
        &["chat_turns"],
        true,
    );
    explain(
        "chat_turns.chain_cte",
        "WITH RECURSIVE chain_ids(id, parent_id, depth) AS (
             SELECT id, parent_id, 0 FROM chat_turns WHERE id = 2
             UNION ALL
             SELECT t.id, t.parent_id, c.depth + 1 FROM chat_turns t JOIN chain_ids c ON t.id = c.parent_id WHERE c.depth + 1 < 40
         )
         SELECT t.id, t.parent_id, t.role, t.author_id, t.content_json, t.provider, t.model,
                t.continuation_id, t.native_json, t.channel_id, t.started_at, t.error, t.created_at
         FROM chain_ids c JOIN chat_turns t ON t.id = c.id ORDER BY c.depth DESC",
        &["chat_turns"],
        false,
    );

    // chat_emoji
    explain(
        "chat_emoji.guild_lookup",
        "SELECT emoji_id, description, short_description FROM chat_emoji WHERE guild_id = 10",
        &["chat_emoji"],
        true,
    );

    // memory_changes: activity, prune_changes, prune_stale_changes
    explain(
        "memory_changes.activity",
        "SELECT (SELECT count(*) FROM memory_changes WHERE at >= 50), (SELECT max(at) FROM memory_reflections)",
        &["memory_changes"],
        true,
    );
    explain(
        "memory_changes.prune_changes",
        "DELETE FROM memory_changes WHERE at < 200 AND (scope NOT GLOB 'server:*' OR at <= coalesce((SELECT r.at FROM memory_reflections r WHERE r.scope = memory_changes.scope), 0))",
        &["memory_changes", "memory_reflections"],
        true,
    );
    explain(
        "memory_changes.stale_unreflected",
        "DELETE FROM memory_changes WHERE at < 200 AND (at < 100 OR (at < 200 AND (scope NOT GLOB 'server:*' OR at <= coalesce((SELECT r.at FROM memory_reflections r WHERE r.scope = memory_changes.scope), 0))))",
        &["memory_changes", "memory_reflections"],
        true,
    );

    // memory_files GLOB 'server:*' & due_reflections
    explain(
        "memory_files.glob_server_prefix",
        "SELECT scope, content FROM memory_files WHERE scope GLOB 'server:*' AND path = '/memories/a.md' ORDER BY scope",
        &["memory_files"],
        // Migration 8 (`memory_files_path_updated`) intentionally prefers equality lookup on
        // `path = ?` over scanning all `server:*` PK rows, sorting only the matched rows by `scope`.
        false,
    );
    explain(
        "memory_changes.due_reflections_glob",
        "SELECT c.scope FROM memory_changes c LEFT JOIN memory_reflections r ON r.scope = c.scope WHERE c.scope GLOB 'server:*' AND c.user_id != 2 AND c.path != '/memories/vivy/mood.md' AND (r.at IS NULL OR r.at <= 100) GROUP BY c.scope HAVING max(c.at) > coalesce(max(r.at), 0)",
        &["memory_changes", "memory_reflections"],
        false,
    );

    // memory_embeddings
    explain(
        "memory_embeddings.embeddings_in_scope",
        "SELECT e.path, e.chunk_idx, e.chunk_text, e.vector FROM memory_embeddings e INNER JOIN memory_files f ON f.scope = e.scope AND f.path = e.path WHERE e.scope = 'server:10' AND e.model = 'gemini-embedding-001'",
        &["memory_embeddings", "memory_files"],
        true,
    );

    // cards_cards & cards_responses
    explain(
        "cards.stats_open",
        "SELECT count(*) FROM cards_cards WHERE closed = 0",
        &["cards_cards"],
        true,
    );
    explain(
        "cards.list_cards_guild",
        "SELECT c.id, c.guild_id, c.channel_id, c.message_id, c.creator_id, c.kind, c.title, c.closed, c.created_at,
                (SELECT count(*) FROM cards_responses r WHERE r.card_id = c.id),
                (SELECT count(DISTINCT r.user_id) FROM cards_responses r WHERE r.card_id = c.id)
         FROM cards_cards c WHERE c.guild_id = 10 AND c.closed = 0 ORDER BY c.closed ASC, c.id DESC LIMIT 20",
        &["cards_cards", "cards_responses"],
        true,
    );
    explain(
        "cards.list_cards_dm",
        "SELECT c.id, c.guild_id, c.channel_id, c.message_id, c.creator_id, c.kind, c.title, c.closed, c.created_at,
                (SELECT count(*) FROM cards_responses r WHERE r.card_id = c.id),
                (SELECT count(DISTINCT r.user_id) FROM cards_responses r WHERE r.card_id = c.id)
         FROM cards_cards c WHERE c.guild_id IS NULL AND c.channel_id = 20 AND c.closed = 0 ORDER BY c.closed ASC, c.id DESC LIMIT 20",
        &["cards_cards", "cards_responses"],
        true,
    );
    explain(
        "cards.scope_counts_guild",
        "SELECT count(*) FILTER (WHERE closed = 0), count(*) FROM cards_cards WHERE guild_id = 10",
        &["cards_cards"],
        true,
    );

    // snails: snail_pictures (hash0_after), snail_picture_crops (crops_after), snail_crawl, snail_failures
    explain(
        "snails.pictures_after",
        "SELECT message_id, position, aspect, hash0 FROM snail_pictures
         WHERE guild_id = 10 AND (aspect, message_id, position) > (0.5, 0, -1) AND aspect <= 2.0 AND message_id < 999
         ORDER BY aspect, message_id, position LIMIT 5000",
        &["snail_pictures"],
        true,
    );
    explain(
        "snails.picture_crops_after",
        "SELECT message_id, position, aspect, crops FROM snail_picture_crops
         WHERE guild_id = 10 AND (aspect, message_id, position) > (0.5, 0, -1) AND aspect <= 2.0 AND message_id < 999
         ORDER BY aspect, message_id, position LIMIT 5000",
        &["snail_picture_crops"],
        true,
    );
    explain(
        "snails.snail_crawl_guild",
        "SELECT channel_id, before_id FROM snail_crawl WHERE guild_id = 10 AND finished = 0 ORDER BY channel_id",
        &["snail_crawl"],
        false,
    );
    explain(
        "snails.snail_failures_due",
        "SELECT message_id, channel_id, guild_id, author_id, source FROM snail_failures WHERE next_try <= 500 AND attempts < 3 ORDER BY next_try LIMIT 10",
        &["snail_failures"],
        true,
    );
    explain(
        "snails.snail_failures_guild",
        "SELECT host, count(*), error, max(last_tried) FROM snail_failures WHERE guild_id = 10 AND attempts < 3 GROUP BY host",
        &["snail_failures"],
        false,
    );

    // music_tracks
    explain(
        "music.generated_since",
        "SELECT COUNT(*), COALESCE(SUM(usd), 0) FROM music_tracks WHERE at >= 50",
        &["music_tracks"],
        true,
    );
    explain(
        "music.generated_for_since",
        "SELECT COUNT(*) FROM music_tracks WHERE user_id = 1 AND at >= 50",
        &["music_tracks"],
        true,
    );
    explain(
        "music.find_by_filename",
        "SELECT id, user_id, interaction_id, parent_interaction_id, model, title, filename, edit_mode, prompt, lyrics, at
         FROM music_tracks WHERE channel_id = 20 AND interaction_id != '' AND LOWER(filename) IN (LOWER('song.mp3'), LOWER('SPOILER_song.mp3'))
         ORDER BY at DESC, id DESC LIMIT 1",
        &["music_tracks"],
        false,
    );

    // wheel_seasons: seasons + load_season claims & bets
    explain(
        "wheel.seasons_guild",
        "SELECT id, guild_id, started_at, ended_at FROM wheel_seasons WHERE guild_id = 10 ORDER BY id",
        &["wheel_seasons"],
        true,
    );
    explain(
        "wheel.load_season_claims",
        "SELECT c.round_id, c.user_id FROM wheel_claims c JOIN wheel_rounds r ON r.id = c.round_id WHERE r.season_id = 1 ORDER BY c.round_id, c.rowid",
        &["wheel_claims", "wheel_rounds"],
        false,
    );
    explain(
        "wheel.load_season_bets",
        "SELECT b.round_id, b.by_id, b.on_id, b.amount FROM wheel_bets b JOIN wheel_rounds r ON r.id = b.round_id WHERE r.season_id = 1 ORDER BY b.round_id, b.rowid",
        &["wheel_bets", "wheel_rounds"],
        false,
    );

    // games_hunger_kills: victim_id lookup (nemesis)
    explain(
        "games.hunger_kills_victim",
        "SELECT k.killer_id, COUNT(*) FROM games_hunger_kills k JOIN games_hunger_games g ON g.id = k.game_id WHERE g.guild_id = 10 AND k.victim_id = 3 GROUP BY k.killer_id",
        &["games_hunger_kills", "games_hunger_games"],
        false,
    );

    // claude_uploads: get, forget, prune_expired
    explain(
        "claude_uploads.get",
        "SELECT file_id, expires_at FROM claude_uploads WHERE content = 'k1'",
        &["claude_uploads"],
        true,
    );
    explain(
        "claude_uploads.forget",
        "DELETE FROM claude_uploads WHERE file_id = 'file_1'",
        &["claude_uploads"],
        true,
    );
    explain(
        "claude_uploads.prune_expired",
        "DELETE FROM claude_uploads WHERE expires_at < 500",
        &["claude_uploads"],
        true,
    );
}
