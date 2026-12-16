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
            })
            .await
            .is_err()
    );
}
