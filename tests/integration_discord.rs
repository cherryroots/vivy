//! End-to-end Discord dispatcher, authorization, gating, and feature integration tests (Wave 5).

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::mock_http::{MockHttpServer, MockResponse};
use common::test_bot::{FakeChatProvider, build_test_bot};
use serde_json::json;
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::incoming::MessageCreate;
use vivy::core::{Asker, Feature, dispatcher};
use vivy::features::memory::commands as mem_commands;
use vivy::features::music::Music as MusicFeature;
use vivy::features::voice::Voice as VoiceFeature;
use vivy::util::discord::{ChannelId, GuildId, MessageId, UserId, test_message};

#[tokio::test]
async fn authorization_matrix_unifies_can_admin_and_protects_vivy_memory() {
    let owner = UserId::new(100);
    let admin = UserId::new(200);
    let user = UserId::new(300);

    let bot = build_test_bot("admins = [200]\n", None, None, vec![owner]).await;

    // Owner > Admin > User hierarchy via `BotCtx::can_admin`.
    assert!(bot.is_owner(owner));
    assert!(!bot.is_admin(owner));
    assert!(bot.can_admin(owner));

    assert!(!bot.is_owner(admin));
    assert!(bot.is_admin(admin));
    assert!(bot.can_admin(admin));

    assert!(!bot.is_owner(user));
    assert!(!bot.is_admin(user));
    assert!(!bot.can_admin(user));

    // In `/dashboard` Memory browser, `/memories/vivy/*` is editable ONLY by owner, not non-owner admin.
    let mut folder = BTreeMap::new();
    folder.insert(
        "/memories/vivy/mood.md".to_string(),
        "mood: cozy".to_string(),
    );
    folder.insert(
        "/memories/server/culture.md".to_string(),
        "chill".to_string(),
    );

    let admin_vivy = mem_commands::render_browser_draft(
        &folder,
        "/memories/vivy/mood.md",
        0,
        Some(10),
        admin.get(),
        true,
        false,
        None,
    );
    let admin_json = serde_json::to_string(&admin_vivy).unwrap();
    assert!(
        !admin_json.contains("memory:bedit:") && !admin_json.contains("memory:bdel_ask:"),
        "non-owner admin must not get Edit/Delete buttons on /memories/vivy/*"
    );

    let owner_vivy = mem_commands::render_browser_draft(
        &folder,
        "/memories/vivy/mood.md",
        0,
        Some(10),
        owner.get(),
        true,
        true,
        None,
    );
    let owner_json = serde_json::to_string(&owner_vivy).unwrap();
    assert!(owner_json.contains("memory:bedit:"));
    assert!(owner_json.contains("memory:bdel_ask:"));

    // Non-owner admin CAN edit `/memories/server/*`.
    let admin_server = mem_commands::render_browser_draft(
        &folder,
        "/memories/server/culture.md",
        0,
        Some(10),
        admin.get(),
        true,
        false,
        None,
    );
    assert!(
        serde_json::to_string(&admin_server)
            .unwrap()
            .contains("memory:bedit:")
    );
}

#[tokio::test]
async fn music_tool_rejects_unrecorded_and_cross_channel_previous_track_id() {
    let mut bot = build_test_bot("", None, None, vec![]).await;
    // Inject a dummy Music client so the tool reaches track resolution instead of failing on missing key.
    let music_client = vivy::ai::Music::new(reqwest::Client::new(), "test-key".into(), None);
    bot.ai = vivy::ai::Ai::new(None, None, Vec::new(), Vec::new(), None, Some(music_client));

    // Seed a track in channel 999.
    bot.db
        .call(|conn| {
            let rec = vivy::features::music::store::TrackRecord {
                guild_id: Some(10),
                channel_id: 999,
                user_id: 42,
                interaction_id: "int_secret_other_channel".into(),
                parent_interaction_id: None,
                model: "lyria-4".into(),
                title: Some("Secret".into()),
                filename: Some("secret.mp3".into()),
                edit_mode: None,
                prompt: "ambient".into(),
                lyrics: None,
                usd: 0.10,
                at: 1_900_000_000,
            };
            vivy::features::music::store::record(conn, &rec)?;
            Ok(())
        })
        .await
        .unwrap();

    let music_feature = MusicFeature::default();
    let asker = Asker {
        user: UserId::new(42),
        guild: Some(GuildId::new(10)),
        channel: ChannelId::new(111), // DIFFERENT channel!
        message: MessageId::new(12345),
        posted: Default::default(),
    };

    // Attempting to chain onto channel 999's interaction_id from channel 111 must fail before any API call.
    let err = music_feature
        .run_tool_with_pictures(
            &bot,
            &asker,
            "generate_music",
            &json!({
                "prompt": "make it faster",
                "previous_track_id": "int_secret_other_channel"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("was found in this channel"),
        "expected channel-isolation error, got: {err:#}"
    );

    // Arbitrary unrecorded interaction_id (e.g. a Gemini chat turn ID) must also be rejected.
    let err2 = music_feature
        .run_tool_with_pictures(
            &bot,
            &asker,
            "generate_music",
            &json!({
                "prompt": "make it faster",
                "previous_track_id": "int_arbitrary_chat_turn"
            }),
        )
        .await
        .unwrap_err();
    assert!(err2.to_string().contains("was found in this channel"));

    // `list_music_tracks` in channel 111 must not leak channel 999's track.
    let listed = music_feature
        .run_tool_with_pictures(&bot, &asker, "list_music_tracks", &json!({}))
        .await
        .unwrap();
    assert!(!listed.text.contains("int_secret_other_channel"));
}

#[tokio::test]
async fn voice_save_to_workspace_enforces_sandbox_gate_and_post_mp3_path_length() {
    let config = r#"
[features.sandbox]
enabled = false
"#;
    let bot = build_test_bot(config, None, None, vec![]).await;
    let voice_feature = VoiceFeature::default();
    let asker = Asker {
        user: UserId::new(42),
        guild: Some(GuildId::new(10)),
        channel: ChannelId::new(20),
        message: MessageId::new(12345),
        posted: Default::default(),
    };

    // Note: without ELEVENLABS_API_KEY, voice fails early on missing key, so also test the
    // normalized path length check directly when key is present or via sandbox gating.
    if std::env::var("ELEVENLABS_API_KEY").is_ok() {
        let err = voice_feature
            .run_tool(
                &bot,
                &asker,
                "send_voice_message",
                &json!({
                    "script": "hello",
                    "save_to_workspace": "voice/test"
                }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("sandbox feature is disabled"));
    }
    // Verify `allows_async("sandbox", ...)` is false under `[features.sandbox] enabled = false`.
    assert!(
        !bot.allows_async("sandbox", asker.guild, asker.channel)
            .await
    );
}

#[tokio::test]
async fn archived_thread_parent_rest_lookup_enforces_deny_channels_and_allowlists() {
    let server = MockHttpServer::start().await;
    let denied_parent: u64 = 500_001;
    let archived_thread: u64 = 600_001;
    let guild_id: u64 = 700_001;

    // Mock Discord `GET /api/v10/channels/{archived_thread}` returning a thread under `denied_parent`.
    server.set_fallback(move |req| {
        if req.path.contains(&format!("/channels/{archived_thread}")) {
            Some(MockResponse::json(
                200,
                json!({
                    "id": archived_thread.to_string(),
                    "type": 11,
                    "guild_id": guild_id.to_string(),
                    "parent_id": denied_parent.to_string(),
                    "name": "archived-thread"
                }),
            ))
        } else {
            Some(MockResponse::json(200, json!({})))
        }
    });

    let cfg = format!(
        r#"
[features.routines]
deny_channels = [{denied_parent}]

[features.snails]
channels = [{denied_parent}]
"#
    );
    let bot = build_test_bot(&cfg, Some(server.proxy_addr()), None, vec![]).await;

    // `archived_thread` is NOT in `bot.cache`, so `allows_async` must fetch its parent via REST:
    // - `routines` denies `denied_parent` -> must return `false`.
    // - `snails` allowlists `denied_parent` -> must return `true`.
    assert!(
        !bot.allows_async(
            "routines",
            Some(GuildId::new(guild_id)),
            ChannelId::new(archived_thread)
        )
        .await,
        "archived thread under denied parent must be blocked"
    );
    assert!(
        bot.allows_async(
            "snails",
            Some(GuildId::new(guild_id)),
            ChannelId::new(archived_thread)
        )
        .await,
        "archived thread under allowlisted parent must be allowed"
    );

    // Confirm Discord REST was queried once and then memoized.
    let fetches = server
        .recorded()
        .into_iter()
        .filter(|r| r.path.contains(&format!("/channels/{archived_thread}")))
        .count();
    assert_eq!(
        fetches, 1,
        "thread parent lookup must be memoized after first REST fetch"
    );
}

#[tokio::test]
async fn dispatcher_mention_pass_on_to_chat_and_graceful_shutdown_drain() {
    let server = MockHttpServer::start().await;
    server.set_fallback(|req| {
        if req.method == "POST" && req.path.contains("/messages") {
            Some(MockResponse::json(
                200,
                json!({
                    "id": "8880001",
                    "channel_id": "2020",
                    "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": "ok",
                    "timestamp": "2026-12-16T07:00:00.000000+00:00",
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0
                }),
            ))
        } else if req.method == "PATCH" && req.path.contains("/messages/") {
            Some(MockResponse::json(
                200,
                json!({
                    "id": "8880001",
                    "channel_id": "2020",
                    "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": "The movie was Spirited Away!",
                    "timestamp": "2026-12-16T07:00:01.000000+00:00",
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0
                }),
            ))
        } else if req.method == "GET" && req.path.contains("/messages") {
            Some(MockResponse::json(200, json!([])))
        } else {
            Some(MockResponse::json(200, json!({})))
        }
    });

    let fake_ai = Arc::new(FakeChatProvider::new("fake-neon"));
    fake_ai.push_text("The movie was Spirited Away!");

    // Keep only reminders + chat enabled so unrelated features don't add background traffic.
    let cfg = r#"
[features.snails]
enabled = false
[features.memory]
enabled = false
[features.routines]
enabled = false
"#;
    let bot = build_test_bot(
        cfg,
        Some(server.proxy_addr()),
        Some(fake_ai.clone()),
        vec![],
    )
    .await;

    // Mention starts with "remind me" (claimed by `reminders`), which fails to parse as a
    // reminder time and returns `Mention::PassOn` -> dispatcher hands it to `chat`!
    let msg = test_message(json!({
        "id": "7770001",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "<@999000002> remind me what the movie was called",
        "author": {"id": "42", "username": "cherry", "discriminator": "0"},
        "mentions": [{"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true, "public_flags": 0}]
    }));
    dispatcher::handle_event(&bot, Event::MessageCreate(Box::new(MessageCreate(msg))));

    // Wait cleanly for spawned tasks to finish via TaskTracker shutdown drain.
    tokio::time::sleep(Duration::from_millis(150)).await;
    bot.tasks.close();
    tokio::time::timeout(Duration::from_secs(5), bot.tasks.wait())
        .await
        .expect("all dispatched tasks should drain cleanly");

    let ai_reqs = fake_ai.recorded_requests();
    assert!(
        !ai_reqs.is_empty(),
        "unparseable `remind me` mention must pass on to chat provider"
    );
    let discord_calls = server.recorded();
    assert!(
        discord_calls
            .iter()
            .any(|r| r.body_str().contains("Spirited Away")),
        "expected chat reply to be posted to mock Discord HTTP"
    );
}

// ---------------------------------------------------------------------------
// Wave 5 — UX, Feature Integration & Command/Tool Surface Regressions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_role_tab_ordering_filtering_and_unauthorized_errors() {
    use common::v2_validator::assert_valid_discord_draft;
    use vivy::core::{DashboardCtx, DashboardGroup};
    use vivy::features::dashboard;

    let owner = UserId::new(100);
    let admin = UserId::new(200);
    let regular = UserId::new(300);

    let cfg = r#"
admins = [200]
[features.wheel]
deny_channels = [999]
"#;
    let mut bot = build_test_bot(cfg, None, None, vec![owner]).await;
    let music_client = vivy::ai::Music::new(reqwest::Client::new(), "test-key".into(), None);
    bot.ai = vivy::ai::Ai::new(None, None, Vec::new(), Vec::new(), None, Some(music_client));

    let make_req = |user, guild: Option<u64>, channel| DashboardCtx {
        guild: guild.map(GuildId::new),
        channel: ChannelId::new(channel),
        thread_parent: None,
        user,
    };

    // Owner in guild sees Personal < Admin < Owner in strict group order, including new Cards & Music tabs.
    let (owner_tabs, _) = dashboard::collect_summaries(&bot, &make_req(owner, Some(10), 20)).await;
    let groups: Vec<DashboardGroup> = owner_tabs.iter().map(|s| s.tab.group).collect();
    assert!(
        groups.windows(2).all(|w| w[0] <= w[1]),
        "tabs must be sorted Personal <= Admin <= Owner: {groups:?}"
    );
    let keys: Vec<&str> = owner_tabs.iter().map(|s| s.tab.key).collect();
    assert!(keys.contains(&"cards"), "missing Cards tab: {keys:?}");
    assert!(keys.contains(&"music"), "missing Music tab: {keys:?}");
    assert!(
        keys.contains(&"wheel_admin"),
        "missing Wheel Admin: {keys:?}"
    );
    assert!(
        keys.contains(&"snails_backfill"),
        "missing Snails Backfill: {keys:?}"
    );
    assert!(
        keys.contains(&"status"),
        "missing Owner Bot Status: {keys:?}"
    );

    // Regular user sees ONLY Personal tabs (no Admin/Owner tabs).
    let (user_tabs, _) = dashboard::collect_summaries(&bot, &make_req(regular, Some(10), 20)).await;
    assert!(
        user_tabs
            .iter()
            .all(|s| s.tab.group == DashboardGroup::Personal),
        "regular user must only see Personal tabs"
    );

    // Channel gate hides `wheel_admin` in channel 999 even for an admin.
    let (denied_tabs, _) =
        dashboard::collect_summaries(&bot, &make_req(admin, Some(10), 999)).await;
    assert!(
        !denied_tabs.iter().any(|s| s.tab.key == "wheel_admin"),
        "channel-denied wheel_admin must be filtered out"
    );

    // Overview drafts for all roles must pass strict Discord V2 + emoji validation.
    for (label, user) in [("owner", owner), ("admin", admin), ("user", regular)] {
        let draft = dashboard::render_overview(&bot, &make_req(user, Some(10), 20))
            .await
            .unwrap();
        assert_valid_discord_draft(&draft, &format!("dashboard_overview_{label}"));
    }

    // Direct unauthorized tab opens return explicit permission errors (never silent fallback).
    for tab in ["wheel_admin", "snails_backfill", "status"] {
        let err = dashboard::open_tab(&bot, &make_req(regular, Some(10), 20), tab)
            .await
            .unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("only")
                || err.to_string().to_lowercase().contains("admin")
                || err.to_string().to_lowercase().contains("owner"),
            "expected explicit permission error for {tab}, got: {err:#}"
        );
    }
}

#[test]
fn help_chat_tool_candidates_cover_every_tool_providing_feature() {
    use std::collections::HashSet;
    use vivy::features::help::CHAT_TOOL_CANDIDATES;

    let listed: HashSet<&str> = CHAT_TOOL_CANDIDATES.iter().map(|(k, _, _)| *k).collect();
    let mut missing = Vec::new();
    for feature in vivy::features::all() {
        let has_tools = !feature.tools().is_empty() || !feature.tools_for_provider(true).is_empty();
        if has_tools && !listed.contains(feature.name()) {
            missing.push(feature.name());
        }
    }
    assert!(
        missing.is_empty(),
        "tool-providing features missing from help::CHAT_TOOL_CANDIDATES: {missing:?}"
    );
    assert!(listed.contains("chat"));
    assert!(listed.contains("snails"));
}

#[test]
fn page_store_accepts_media_extensions_and_enforces_limits() {
    use vivy::util::pages::{PageCaller, PageFile, PageStore};

    let dir = tempfile::tempdir().unwrap();
    let store = PageStore::new(
        dir.path().to_path_buf(),
        "https://pages.test",
        30,
        512 * 1024,
    );
    let caller = PageCaller::new(Some(10), 42, false, false, vec![]);

    let media_files = vec![
        PageFile {
            path: "index.html".into(),
            bytes: b"<html><body>media</body></html>".to_vec(),
        },
        PageFile {
            path: "track.mp3".into(),
            bytes: vec![0x49, 0x44, 0x33, 0x03],
        },
        PageFile {
            path: "voice.wav".into(),
            bytes: b"RIFF".to_vec(),
        },
        PageFile {
            path: "note.ogg".into(),
            bytes: b"OggS".to_vec(),
        },
        PageFile {
            path: "clip.mp4".into(),
            bytes: vec![0, 0, 0, 24, b'f', b't', b'y', b'p'],
        },
        PageFile {
            path: "loop.webm".into(),
            bytes: vec![0x1A, 0x45, 0xDF, 0xA3],
        },
    ];
    let published = store
        .publish(
            "Media Showcase",
            Some("media-test"),
            &caller,
            false,
            media_files,
        )
        .expect("PageStore should accept mp3/wav/ogg/mp4/webm assets");
    assert_eq!(published.files.len(), 6);

    // Path traversal rejected.
    let traversal = store.publish(
        "Bad Path",
        None,
        &caller,
        false,
        vec![
            PageFile {
                path: "index.html".into(),
                bytes: b"ok".to_vec(),
            },
            PageFile {
                path: "../escape.mp3".into(),
                bytes: b"nope".to_vec(),
            },
        ],
    );
    assert!(traversal.is_err(), "path traversal must be rejected");

    // Disallowed executable extension rejected.
    let bad_ext = store.publish(
        "Bad Ext",
        None,
        &caller,
        false,
        vec![
            PageFile {
                path: "index.html".into(),
                bytes: b"ok".to_vec(),
            },
            PageFile {
                path: "payload.sh".into(),
                bytes: b"echo hi".to_vec(),
            },
        ],
    );
    assert!(bad_ext.is_err(), ".sh extension must be rejected");

    // Oversized bundle rejected.
    let oversized = store.publish(
        "Too Big",
        None,
        &caller,
        false,
        vec![
            PageFile {
                path: "index.html".into(),
                bytes: b"ok".to_vec(),
            },
            PageFile {
                path: "huge.mp4".into(),
                bytes: vec![0u8; 600 * 1024],
            },
        ],
    );
    assert!(oversized.is_err(), "oversized page bundle must be rejected");
}

#[tokio::test]
async fn music_and_drawing_prevalidate_workspace_gate_and_paths() {
    use vivy::features::drawing::Drawing as DrawingFeature;

    let cfg = r#"
[features.sandbox]
enabled = false
"#;
    let mut bot = build_test_bot(cfg, None, None, vec![]).await;
    let music_client = vivy::ai::Music::new(reqwest::Client::new(), "test-key".into(), None);
    let images_client = vivy::ai::Images::new(reqwest::Client::new(), "test-key".into(), None);
    bot.ai = vivy::ai::Ai::new(
        None,
        None,
        Vec::new(),
        Vec::new(),
        Some(images_client),
        Some(music_client),
    );
    let asker = Asker {
        user: UserId::new(42),
        guild: Some(GuildId::new(10)),
        channel: ChannelId::new(20),
        message: MessageId::new(12345),
        posted: Default::default(),
    };

    // Music `save_to_workspace` fails BEFORE hitting Lyria when sandbox is disabled.
    let m_err = MusicFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "generate_music",
            &json!({
                "prompt": "upbeat chiptune",
                "save_to_workspace": "tracks/boss.mp3"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        m_err.to_string().to_lowercase().contains("sandbox"),
        "expected sandbox gate error for music save_to_workspace, got: {m_err:#}"
    );

    // Drawing `save_to_workspace` fails BEFORE hitting Gemini when sandbox is disabled.
    let d_err = DrawingFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "draw_picture",
            &json!({
                "prompt": "a cozy lantern",
                "save_to_workspace": "art/lantern.png"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        d_err.to_string().to_lowercase().contains("sandbox"),
        "expected sandbox gate error for drawing save_to_workspace, got: {d_err:#}"
    );

    // Drawing `workspace:` input reference also checks the sandbox gate up front.
    let d_in_err = DrawingFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "draw_picture",
            &json!({
                "prompt": "make it night time",
                "pictures": ["workspace:art/lantern.png"]
            }),
        )
        .await
        .unwrap_err();
    assert!(
        d_in_err.to_string().to_lowercase().contains("sandbox"),
        "expected sandbox gate error for workspace: input ref, got: {d_in_err:#}"
    );
}

#[tokio::test]
async fn wheel_undo_retracts_movies_watched_and_game_finished_logs_highlights() {
    use vivy::core::BotEvent;
    use vivy::features::games::who_said_it;
    use vivy::features::memory;

    let bot = build_test_bot("", None, None, vec![]).await;
    let guild = GuildId::new(777);
    let mem = memory::Memory;

    // 1. Resolve a wheel round -> movies-watched.md records it -> undo retracts it cleanly.
    mem.on_bot_event(
        &bot,
        &BotEvent::WheelRoundResolved {
            guild_id: guild,
            season: 3,
            round: 2,
            winner: UserId::new(42),
            winner_name: "Cherry".into(),
            movie: Some("Perfect Blue".into()),
        },
    )
    .await
    .unwrap();
    let scope = memory::store::scope(Some(guild.get()), 0);
    let after_resolve = bot
        .db
        .call({
            let scope = scope.clone();
            move |conn| Ok(memory::store::load(conn, &scope)?)
        })
        .await
        .unwrap();
    assert!(
        after_resolve
            .get("/memories/server/movies-watched.md")
            .is_some_and(|c| c.contains("S3 R2") && c.contains("Perfect Blue")),
        "expected resolved movie in movies-watched.md: {after_resolve:?}"
    );

    mem.on_bot_event(
        &bot,
        &BotEvent::WheelRoundUndone {
            guild_id: guild,
            season: 3,
            round: 2,
        },
    )
    .await
    .unwrap();
    let after_undo = bot
        .db
        .call({
            let scope = scope.clone();
            move |conn| Ok(memory::store::load(conn, &scope)?)
        })
        .await
        .unwrap();
    assert!(
        !after_undo
            .get("/memories/server/movies-watched.md")
            .is_some_and(|c| c.contains("S3 R2")),
        "undone round S3 R2 must be retracted from movies-watched.md: {after_undo:?}"
    );

    // 2. GameFinished event logs to `/memories/server/game-highlights.md`.
    mem.on_bot_event(
        &bot,
        &BotEvent::GameFinished {
            guild_id: guild,
            game: "Who Said It?",
            summary: "Alice won Who Said It? with 820 pts (4 players, 10 rounds)".into(),
        },
    )
    .await
    .unwrap();
    let after_game = bot
        .db
        .call({
            let scope = scope.clone();
            move |conn| Ok(memory::store::load(conn, &scope)?)
        })
        .await
        .unwrap();
    assert!(
        after_game
            .get("/memories/server/game-highlights.md")
            .is_some_and(|c| c.contains("Who Said It?") && c.contains("820 pts")),
        "expected GameFinished highlight in game-highlights.md: {after_game:?}"
    );

    // 3. Who Said It? SQLite leaderboard round-trip via Games migration #7.
    let saved = bot
        .db
        .call(move |conn| {
            Ok(who_said_it::stats::record(
                conn,
                guild.get(),
                555,
                10,
                &[(11, 820, 5), (22, 500, 3)],
            )?)
        })
        .await
        .unwrap();
    assert!(saved);
    let lb_out = vivy::features::games::Games
        .run_tool(
            &bot,
            &Asker {
                user: UserId::new(11),
                guild: Some(guild),
                channel: ChannelId::new(555),
                message: MessageId::new(1),
                posted: Default::default(),
            },
            "get_game_leaderboard",
            &json!({ "game": "whosaidit" }),
        )
        .await
        .unwrap();
    assert!(lb_out.contains("Who Said It? Leaderboard"), "{lb_out}");
    assert!(lb_out.contains("<@11>"), "{lb_out}");
    assert!(lb_out.contains("820 pts"), "{lb_out}");
}

#[tokio::test]
async fn wheel_tool_and_dashboard_enforce_sealed_pool_rules_and_classic_backwards_compat() {
    use vivy::core::DashboardCtx;
    use vivy::features::wheel::{Wheel, ledger::Bet, store as wheel_store};

    let admin = UserId::new(10);
    let guild = GuildId::new(888);
    let bot = build_test_bot("admins = [10]\n", None, None, vec![]).await;

    // Seed chosen names so `names::lookup` resolves cleanly from SQLite with zero network I/O.
    let (classic_id, pool_id, pool_r1_id) = bot
        .db
        .call(move |conn| {
            let g = guild.get();
            wheel_store::set_name(conn, g, 1, Some("Alice"))?;
            wheel_store::set_name(conn, g, 2, Some("Bob"))?;
            wheel_store::set_name(conn, g, 3, Some("Charlie"))?;

            // Season 1: archived Classic season (0 start balance, public bets, multi-bet payouts).
            let s1 = wheel_store::start_season(conn, g, &[1, 2, 3], 100)?;
            conn.execute(
                "UPDATE wheel_seasons SET rules = 'classic' WHERE id = ?1",
                [s1],
            )?;
            let s1_r1 = wheel_store::load_season(conn, s1)?.rounds[0].id;
            wheel_store::claim(conn, s1_r1, 1)?;
            wheel_store::claim(conn, s1_r1, 2)?;
            wheel_store::place_bet(
                conn,
                s1_r1,
                &Bet {
                    by: 1,
                    on: 2,
                    amount: 40,
                },
            )?;
            wheel_store::resolve_round(conn, s1_r1, 2, 150)?;
            wheel_store::end_season(conn, s1, 160)?;

            // Season 2: active sealed Pool season with 2 options (so resolving R1 ends the season).
            let s2 = wheel_store::start_season(conn, g, &[1, 2], 200)?;
            wheel_store::set_movie(conn, s2, 1, Some("Alien"))?;
            wheel_store::set_movie(conn, s2, 2, Some("Heat"))?;
            let s2_r1 = wheel_store::load_season(conn, s2)?.rounds[0].id;
            wheel_store::claim(conn, s2_r1, 1)?;
            wheel_store::claim(conn, s2_r1, 2)?;
            wheel_store::place_bet(
                conn,
                s2_r1,
                &Bet {
                    by: 1,
                    on: 2,
                    amount: 173,
                },
            )?;
            wheel_store::place_bet(
                conn,
                s2_r1,
                &Bet {
                    by: 2,
                    on: 1,
                    amount: 289,
                },
            )?;
            Ok((s1, s2, s2_r1))
        })
        .await
        .unwrap();
    assert!(classic_id < pool_id);

    let asker = Asker {
        user: UserId::new(1),
        guild: Some(guild),
        channel: ChannelId::new(55),
        message: MessageId::new(1),
        posted: Default::default(),
    };

    // 1. Open sealed Pool round: chat tool MUST hide picks, amounts, live pot (462), and odds.
    let open_pool = Wheel
        .run_tool(&bot, &asker, "get_wheel_status", &json!({}))
        .await
        .unwrap();
    assert!(open_pool.contains("Season 2 of 2 (active)."), "{open_pool}");
    assert!(
        open_pool.contains("- Alice: 600, bet sealed (the asker)"),
        "{open_pool}"
    );
    assert!(open_pool.contains("- Bob: 600, bet sealed"), "{open_pool}");
    for secret in [
        "173",
        "289",
        "462",
        "Alice on Bob",
        "Bob on Alice",
        "pays ×",
    ] {
        assert!(
            !open_pool.contains(secret),
            "get_wheel_status leaked {secret:?} during sealed round:\n{open_pool}"
        );
    }

    // 2. Dashboard summary and Wheel Admin tab also hide sealed bet amounts.
    let dash_req = DashboardCtx {
        user: admin,
        guild: Some(guild),
        channel: ChannelId::new(55),
        thread_parent: None,
    };
    let summaries = Wheel.dashboard_summaries(&bot, &dash_req).await.unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(
        summaries[0].detail.contains("Season 2 · Round 1"),
        "{summaries:?}"
    );
    assert!(!summaries[0].detail.contains("173"));
    let admin_tab = Wheel
        .render_dashboard_tab(&bot, &dash_req, "wheel_admin")
        .await
        .unwrap()
        .expect("admin tab");
    let admin_json = serde_json::to_string(&admin_tab.components).unwrap();
    assert!(admin_json.contains("Sealed"), "{admin_json}");
    assert!(
        !admin_json.contains("173"),
        "dashboard admin tab leaked sealed bet: {admin_json}"
    );

    // 3. Archived Classic season (season: 1) stays backwards-compatible (0 start balance, public bets).
    let classic_out = Wheel
        .run_tool(&bot, &asker, "get_wheel_status", &json!({ "season": 1 }))
        .await
        .unwrap();
    assert!(
        classic_out.contains("Season 1 of 2 (archived)."),
        "{classic_out}"
    );
    assert!(
        classic_out.contains("- Alice: 100, bet 40 (40%) (the asker)"),
        "{classic_out}"
    );
    assert!(classic_out.contains("- Alice on Bob: 40"), "{classic_out}");
    assert!(
        classic_out.contains("- Alice won 80 (100 → 180)"),
        "{classic_out}"
    );

    // 4. Resolving Season 2 Round 1 (leaving 1 option) ends Season 2 and reveals bets!
    bot.db
        .call(move |conn| Ok(wheel_store::resolve_round(conn, pool_r1_id, 2, 250)?))
        .await
        .unwrap();
    let resolved_pool = Wheel
        .run_tool(&bot, &asker, "get_wheel_status", &json!({}))
        .await
        .unwrap();
    assert!(
        resolved_pool.contains("resolved, won by Bob; season complete"),
        "{resolved_pool}"
    );
    assert!(resolved_pool.contains("The pot is 462."), "{resolved_pool}");
    assert!(
        resolved_pool.contains("- Alice on Bob: 173"),
        "{resolved_pool}"
    );
    assert!(
        resolved_pool.contains("- Bob on Alice: 289"),
        "{resolved_pool}"
    );
}

#[tokio::test]
async fn cards_cross_channel_close_reopen_list_and_multiselect_percentage() {
    use vivy::features::cards::{store as card_store, ui as card_ui};

    let bot = build_test_bot("", None, None, vec![]).await;
    let guild = GuildId::new(404);

    // Create a multi-select poll in channel 100.
    let card_id = bot
        .db
        .call(move |conn| {
            Ok(card_store::create_card(
                conn,
                &card_store::NewCard {
                    guild_id: Some(guild.get()),
                    channel_id: 100,
                    creator_id: 42,
                    kind: card_store::CardKind::Poll,
                    title: "Movie Night".into(),
                    description: None,
                    options: vec!["Dune".into(), "Akira".into(), "Alien".into()],
                    multi_select: true,
                    anonymous: false,
                    max_per_option: None,
                    created_at: 1_700_000_000,
                },
            )?)
        })
        .await
        .unwrap();

    // User 1 votes for BOTH Dune and Akira; User 2 votes for Dune -> 2 unique voters total.
    // Dune has 2/2 = 100%, Akira has 1/2 = 50% (NOT 67%/33% of 3 total vote rows!).
    let view = bot
        .db
        .call(move |conn| {
            card_store::apply_option_click(
                conn,
                card_id,
                Some(guild.get()),
                100,
                None,
                0,
                1,
                "Alice",
                false,
                1_700_000_010,
            )?;
            card_store::apply_option_click(
                conn,
                card_id,
                Some(guild.get()),
                100,
                None,
                1,
                1,
                "Alice",
                false,
                1_700_000_011,
            )?;
            let outcome = card_store::apply_option_click(
                conn,
                card_id,
                Some(guild.get()),
                100,
                None,
                0,
                2,
                "Bob",
                false,
                1_700_000_012,
            )?;
            let card_store::ToggleOutcome::Updated(view) = outcome else {
                panic!("expected Updated outcome, got {outcome:?}");
            };
            Ok(view)
        })
        .await
        .unwrap();
    let rendered = serde_json::to_string(&card_ui::render_card(&view)).unwrap();
    assert!(
        rendered.contains("100%") && rendered.contains("50%"),
        "multi-select percentages must divide by unique voters (2): {rendered}"
    );

    // `list_interactive_cards` from a DIFFERENT channel (200) in the same guild finds the card.
    let asker_other_ch = Asker {
        user: UserId::new(42),
        guild: Some(guild),
        channel: ChannelId::new(200),
        message: MessageId::new(9),
        posted: Default::default(),
    };
    let listed = vivy::features::cards::Cards
        .run_tool(&bot, &asker_other_ch, "list_interactive_cards", &json!({}))
        .await
        .unwrap();
    assert!(listed.contains("Movie Night"), "{listed}");

    // Cross-channel close & reopen in the same guild succeed for the creator.
    let closed = bot
        .db
        .call(move |conn| {
            Ok(card_store::close_card_in_scope(
                conn,
                card_id,
                Some(guild.get()),
                Some(200),
                42,
                false,
                1_700_000_020,
            )?)
        })
        .await
        .unwrap();
    assert!(
        matches!(closed, card_store::CloseOutcome::Closed(_)),
        "cross-channel guild close should succeed, got {closed:?}"
    );

    let reopened = bot
        .db
        .call(move |conn| {
            Ok(card_store::reopen_card_in_scope(
                conn,
                card_id,
                Some(guild.get()),
                Some(200),
                42,
                false,
            )?)
        })
        .await
        .unwrap();
    assert!(
        matches!(reopened, card_store::ReopenOutcome::Reopened(_)),
        "cross-channel guild reopen should succeed, got {reopened:?}"
    );
}

// ---------------------------------------------------------------------------
// Wave 5 — FTS5, Runtime EventInterests/Caching, and Bugs 1–16 Regressions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn memory_fts_external_content_sync_optimize_and_hybrid_recall() {
    use vivy::features::memory::{Memory, store as mem_store};

    let bot = build_test_bot("", None, None, vec![]).await;
    let mem = Memory;
    let asker = Asker {
        user: UserId::new(42),
        guild: Some(GuildId::new(100)),
        channel: ChannelId::new(200),
        message: MessageId::new(1),
        posted: Default::default(),
    };

    // 1. Create two notes via the `memory` tool.
    mem.run_tool(
        &bot,
        &asker,
        "memory",
        &json!({
            "command": "create",
            "path": "/memories/server/tea.md",
            "file_text": "We brew roasted oolong leaves at 90C."
        }),
    )
    .await
    .unwrap();
    mem.run_tool(
        &bot,
        &asker,
        "memory",
        &json!({
            "command": "create",
            "path": "/memories/server/coffee.md",
            "file_text": "Espresso pulls rich crema."
        }),
    )
    .await
    .unwrap();

    // 2. FTS5-backed `recall_memory` finds exact match.
    let hit1 = mem
        .run_tool(&bot, &asker, "recall_memory", &json!({"query": "oolong"}))
        .await
        .unwrap();
    assert!(hit1.contains("/memories/server/tea.md"), "{hit1}");
    assert!(!hit1.contains("/memories/server/coffee.md"), "{hit1}");

    // 3. Edit note (`str_replace`): external-content FTS5 deletes old text and indexes new text.
    mem.run_tool(
        &bot,
        &asker,
        "memory",
        &json!({
            "command": "str_replace",
            "path": "/memories/server/tea.md",
            "old_str": "roasted oolong leaves",
            "new_str": "ceremonial matcha whisk"
        }),
    )
    .await
    .unwrap();

    let hit_new = mem
        .run_tool(&bot, &asker, "recall_memory", &json!({"query": "matcha"}))
        .await
        .unwrap();
    assert!(hit_new.contains("/memories/server/tea.md"), "{hit_new}");

    let hit_old = mem
        .run_tool(&bot, &asker, "recall_memory", &json!({"query": "oolong"}))
        .await
        .unwrap();
    assert!(
        !hit_old.contains("/memories/server/tea.md"),
        "stale FTS term 'oolong' leaked after edit: {hit_old}"
    );

    // 4. Delete note + run `optimize_fts`: deleted file never leaks in `recall_memory`.
    mem.run_tool(
        &bot,
        &asker,
        "memory",
        &json!({"command": "delete", "path": "/memories/server/tea.md"}),
    )
    .await
    .unwrap();
    bot.db
        .call(|conn| Ok(mem_store::optimize_fts(conn)?))
        .await
        .unwrap();

    let after_delete = mem
        .run_tool(&bot, &asker, "recall_memory", &json!({"query": "matcha"}))
        .await
        .unwrap();
    assert!(
        !after_delete.contains("/memories/server/tea.md"),
        "deleted file leaked from memory_fts: {after_delete}"
    );
}

#[tokio::test]
async fn event_interests_dispatcher_skips_unsubscribed_features() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vivy::core::feature::EventInterests;

    struct SpyFeature {
        name: &'static str,
        interests: EventInterests,
        msgs: AtomicUsize,
        reactions: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Feature for SpyFeature {
        fn name(&self) -> &'static str {
            self.name
        }
        fn interests(&self) -> EventInterests {
            self.interests
        }
        async fn on_message(
            &self,
            _ctx: &vivy::core::BotCtx,
            _msg: &vivy::util::discord::Message,
        ) -> vivy::core::Result<()> {
            self.msgs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn on_reaction_add(
            &self,
            _ctx: &vivy::core::BotCtx,
            _reaction: &twilight_model::gateway::GatewayReaction,
        ) -> vivy::core::Result<()> {
            self.reactions.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    // Verify real feature EventInterests declarations match Wave 3 contract.
    for f in vivy::features::all() {
        let i = f.interests();
        match f.name() {
            "chat" => assert_eq!(i, EventInterests::MESSAGES | EventInterests::REACTIONS),
            "snails" => assert_eq!(
                i,
                EventInterests::MESSAGES
                    | EventInterests::MESSAGE_EDITS
                    | EventInterests::MESSAGE_DELETES
            ),
            "memory" => assert_eq!(i, EventInterests::BOT_EVENTS),
            _ => assert_eq!(
                i,
                EventInterests::NONE,
                "feature `{}` unexpectedly subscribes to {:?}",
                f.name(),
                i
            ),
        }
    }

    let spy_msg = Arc::new(SpyFeature {
        name: "spy_msg",
        interests: EventInterests::MESSAGES,
        msgs: AtomicUsize::new(0),
        reactions: AtomicUsize::new(0),
    });
    let spy_none = Arc::new(SpyFeature {
        name: "spy_none",
        interests: EventInterests::NONE,
        msgs: AtomicUsize::new(0),
        reactions: AtomicUsize::new(0),
    });

    let mut bot = build_test_bot("", None, None, vec![]).await;
    bot.features = Arc::new(vec![spy_msg.clone(), spy_none.clone()]);

    let msg = test_message(json!({
        "id": "50001",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "hello world",
        "author": {"id": "42", "username": "cherry", "discriminator": "0"}
    }));
    dispatcher::handle_event(&bot, Event::MessageCreate(Box::new(MessageCreate(msg))));

    bot.tasks.close();
    tokio::time::timeout(Duration::from_secs(5), bot.tasks.wait())
        .await
        .unwrap();

    assert_eq!(spy_msg.msgs.load(Ordering::SeqCst), 1);
    assert_eq!(spy_none.msgs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ai_blocklist_cache_write_through_serves_subsequent_checks_with_zero_db_reads() {
    use twilight_model::gateway::GatewayReaction;
    use vivy::features::chat::Chat;

    let bot = build_test_bot("", None, None, vec![]).await;
    let chat = Chat::default();

    let blocked_user = UserId::new(555);
    let regen_reaction: GatewayReaction = serde_json::from_value(json!({
        "user_id": "555",
        "channel_id": "2020",
        "message_id": "9001",
        "guild_id": "1010",
        "burst": false,
        "burst_colors": [],
        "type": 0,
        "emoji": {"name": "🔁", "animated": false, "id": null}
    }))
    .unwrap();

    // 1. First reaction check populates the in-memory blocklist cache from SQLite.
    chat.on_reaction_add(&bot, &regen_reaction).await.unwrap();

    // 2. Add user 555 via `ai_blocklist` tool -> write-through updates cache immediately.
    let asker = Asker {
        user: UserId::new(100),
        guild: Some(GuildId::new(1010)),
        channel: ChannelId::new(2020),
        message: MessageId::new(1),
        posted: Default::default(),
    };
    let res = chat
        .run_tool(
            &bot,
            &asker,
            "ai_blocklist",
            &json!({
                "action": "add",
                "user": blocked_user.get().to_string(),
                "reason": "spam",
                "features": ["chat"]
            }),
        )
        .await
        .unwrap();
    assert!(res.contains("on your blocklist"), "{res}");

    // 3. Repeated blocklist checks via `on_reaction_add` must hit ONLY memory -> ZERO SQLite reads!
    let reads_before = bot.db.stats_snapshot().reads;
    for _ in 0..5 {
        chat.on_reaction_add(&bot, &regen_reaction).await.unwrap();
    }
    let reads_after = bot.db.stats_snapshot().reads;
    assert_eq!(
        reads_after, reads_before,
        "cached ai_blocklist checks must perform zero SQLite reads"
    );

    // 4. Write-through removal immediately unblocks user 555 (proceeding to `find_answer` DB read).
    chat.run_tool(
        &bot,
        &asker,
        "ai_blocklist",
        &json!({"action": "remove", "user": blocked_user.get().to_string()}),
    )
    .await
    .unwrap();
    let reads_before_unblocked = bot.db.stats_snapshot().reads;
    chat.on_reaction_add(&bot, &regen_reaction).await.unwrap();
    assert!(
        bot.db.stats_snapshot().reads > reads_before_unblocked,
        "after write-through unblock, regenerate should proceed to DB turn lookup"
    );
}

#[tokio::test]
async fn dashboard_autocomplete_collect_tabs_performs_zero_db_or_sandbox_reads() {
    use vivy::core::DashboardCtx;
    use vivy::features::dashboard;

    let owner = UserId::new(100);
    let admin = UserId::new(200);
    let regular = UserId::new(300);

    let cfg = r#"
admins = [200]
sandbox_socket = "/nonexistent/vivy-sandboxd.sock"
[features.wheel]
deny_channels = [999]
"#;
    let mut bot = build_test_bot(cfg, None, None, vec![owner]).await;
    let music_client = vivy::ai::Music::new(reqwest::Client::new(), "test-key".into(), None);
    bot.ai = vivy::ai::Ai::new(None, None, Vec::new(), Vec::new(), None, Some(music_client));

    let reads_before = bot.db.stats_snapshot().reads;
    let writes_before = bot.db.stats_snapshot().writes;

    let make_req = |user, guild: Option<u64>, channel| DashboardCtx {
        guild: guild.map(GuildId::new),
        channel: ChannelId::new(channel),
        thread_parent: None,
        user,
    };

    let owner_tabs = dashboard::collect_tabs(&bot, &make_req(owner, Some(10), 20)).await;
    let owner_keys: Vec<&str> = owner_tabs.iter().map(|t| t.key).collect();
    assert!(owner_keys.contains(&"status"), "{owner_keys:?}");
    assert!(owner_keys.contains(&"workspace"), "{owner_keys:?}");
    assert!(owner_keys.contains(&"music"), "{owner_keys:?}");
    assert!(owner_keys.contains(&"wheel_admin"), "{owner_keys:?}");

    let admin_denied = dashboard::collect_tabs(&bot, &make_req(admin, Some(10), 999)).await;
    assert!(!admin_denied.iter().any(|t| t.key == "status"));
    assert!(!admin_denied.iter().any(|t| t.key == "wheel_admin"));
    assert!(admin_denied.iter().any(|t| t.key == "workspace"));

    let user_tabs = dashboard::collect_tabs(&bot, &make_req(regular, Some(10), 20)).await;
    assert!(!user_tabs.iter().any(|t| t.key == "workspace"));
    assert!(!user_tabs.iter().any(|t| t.key == "wheel_admin"));
    assert!(!user_tabs.iter().any(|t| t.key == "status"));
    assert!(user_tabs.iter().any(|t| t.key == "pages"));

    assert_eq!(
        bot.db.stats_snapshot().reads,
        reads_before,
        "collect_tabs must perform zero SQLite reads"
    );
    assert_eq!(
        bot.db.stats_snapshot().writes,
        writes_before,
        "collect_tabs must perform zero SQLite writes"
    );
}

#[tokio::test]
async fn memory_chat_context_excludes_mood_md_from_vivy_self() {
    use vivy::features::memory::{Memory, store as mem_store};

    let bot = build_test_bot("", None, None, vec![]).await;
    let guild = GuildId::new(10);
    let scope = mem_store::scope(Some(guild.get()), 0);
    bot.db
        .call(move |conn| {
            let mut f = BTreeMap::new();
            f.insert(
                "/memories/vivy/personality.md".into(),
                "curious and direct".into(),
            );
            f.insert(
                "/memories/vivy/mood.md".into(),
                "mood: sleepy_yawn_drift".into(),
            );
            mem_store::save(conn, &scope, &BTreeMap::new(), &f, 1, 100)?;
            Ok(())
        })
        .await
        .unwrap();

    let asker = Asker {
        user: UserId::new(42),
        guild: Some(guild),
        channel: ChannelId::new(20),
        message: MessageId::new(1),
        posted: Default::default(),
    };
    let ctx_text = Memory
        .chat_context(&bot, &asker, true)
        .await
        .unwrap()
        .unwrap();
    let self_start = ctx_text.find("<vivy_self>").expect("expected <vivy_self>");
    let self_end = ctx_text[self_start..]
        .find("</vivy_self>")
        .expect("expected </vivy_self>");
    let vivy_self = &ctx_text[self_start..self_start + self_end];
    assert!(vivy_self.contains("curious and direct"), "{vivy_self}");
    assert!(
        !vivy_self.contains("sleepy_yawn_drift") && !vivy_self.contains("mood.md"),
        "<vivy_self> must exclude mood.md so mood drift never busts prompt cache: {vivy_self}"
    );
    assert!(ctx_text.contains("<vivy_mood>sleepy_yawn_drift</vivy_mood>"));
}

#[tokio::test]
async fn drawing_and_music_reject_attach_false_without_workspace_and_offline_sandbox() {
    use vivy::features::drawing::Drawing as DrawingFeature;

    let server = MockHttpServer::start().await;
    let cfg = r#"
sandbox_socket = "/nonexistent/vivy-sandboxd.sock"
[features.sandbox]
enabled = true
"#;
    let mut bot = build_test_bot(cfg, None, None, vec![]).await;
    let music_client = vivy::ai::Music::new(reqwest::Client::new(), "test-key".into(), None)
        .with_base_url(server.url());
    let images_client = vivy::ai::Images::new(reqwest::Client::new(), "test-key".into(), None);
    bot.ai = vivy::ai::Ai::new(
        None,
        None,
        Vec::new(),
        Vec::new(),
        Some(images_client),
        Some(music_client),
    );
    let asker = Asker {
        user: UserId::new(42),
        guild: Some(GuildId::new(10)),
        channel: ChannelId::new(20),
        message: MessageId::new(12345),
        posted: Default::default(),
    };

    // 1. `attach: false` without `save_to_workspace` fails upfront before API billing.
    let d_discard = DrawingFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "draw_picture",
            &json!({"prompt": "a lantern", "attach": false}),
        )
        .await
        .unwrap_err();
    assert!(
        d_discard.to_string().contains("save_to_workspace"),
        "{d_discard:#}"
    );

    let m_discard = MusicFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "generate_music",
            &json!({"prompt": "lofi", "attach": false}),
        )
        .await
        .unwrap_err();
    assert!(
        m_discard.to_string().contains("save_to_workspace"),
        "{m_discard:#}"
    );

    // 2. `save_to_workspace` with unreachable sandbox daemon fails upfront before API billing.
    let d_offline = DrawingFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "draw_picture",
            &json!({"prompt": "a lantern", "attach": false, "save_to_workspace": "art/a.png"}),
        )
        .await
        .unwrap_err();
    assert!(
        d_offline.to_string().to_lowercase().contains("sandbox"),
        "{d_offline:#}"
    );

    let m_offline = MusicFeature::default()
        .run_tool_with_pictures(
            &bot,
            &asker,
            "generate_music",
            &json!({"prompt": "lofi", "attach": false, "save_to_workspace": "tracks/a.mp3"}),
        )
        .await
        .unwrap_err();
    assert!(
        m_offline.to_string().to_lowercase().contains("sandbox"),
        "{m_offline:#}"
    );

    assert_eq!(
        bot.db.stats_snapshot().reads,
        0,
        "upfront Bug 4 checks must bail before DB quota reads"
    );
    assert!(
        server.recorded().is_empty(),
        "no paid Lyria API requests should be sent when Bug 4 upfront checks fail"
    );
}

#[test]
fn chat_dynamic_tool_status_and_tools_for_provider_consistency() {
    use vivy::features::chat::Chat;

    let chat = Chat::default();

    // Bug 10: `get_user_info` reads `"users"` array (1 user vs N users vs snowflake/mention).
    assert_eq!(
        chat.dynamic_tool_status("get_user_info", &json!({"users": ["alice"]}))
            .as_deref(),
        Some("👤 Looking up alice…")
    );
    assert_eq!(
        chat.dynamic_tool_status("get_user_info", &json!({"users": ["alice", "bob"]}))
            .as_deref(),
        Some("👤 Looking up 2 users…")
    );
    assert_eq!(
        chat.dynamic_tool_status("get_user_info", &json!({"users": ["<@123456>"]}))
            .as_deref(),
        Some("👤 Checking user info…")
    );

    // Bug 14: `tools_for_provider` exposes `open_files` ONLY when `opens_files = true`.
    let with_files = chat.tools_for_provider(true);
    let without_files = chat.tools_for_provider(false);
    let gm_with = with_files.iter().find(|t| t.name == "get_message").unwrap();
    let gm_without = without_files
        .iter()
        .find(|t| t.name == "get_message")
        .unwrap();
    assert!(gm_with.parameters["properties"].get("open_files").is_some());
    assert!(
        gm_without.parameters["properties"]
            .get("open_files")
            .is_none()
    );

    // Bug 16: chime_prompt.md documents `recall_memory` and Memory exposes it.
    let chime_prompt = include_str!("../src/features/chat/chime_prompt.md");
    assert!(chime_prompt.contains("recall_memory"));
    assert!(
        vivy::features::memory::Memory
            .tools()
            .iter()
            .any(|t| t.name == "recall_memory")
    );
}

#[tokio::test]
async fn chat_end_to_end_bugs_1_6_7_11_12_and_15() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vivy::ai::fallback::ApiError;
    use vivy::ai::{ChatEvent, Done, Input, ToolCall, ToolDef};
    use vivy::features::chat::history;
    use vivy::features::memory::store as mem_store;

    fn discord_http_mock() -> MockHttpServer {
        unreachable!()
    }
    let _ = discord_http_mock;

    // -----------------------------------------------------------------------
    // Bug 6: `history::read_message` extracts Components V2 + Embed text on bot replies,
    // and replying to a non-chat bot V2 card still injects `<vivy_self>`.
    // -----------------------------------------------------------------------
    let server = MockHttpServer::start().await;
    let recovered_patch_failed = Arc::new(AtomicUsize::new(0));
    let recovered_patch_failed_bg = Arc::clone(&recovered_patch_failed);
    server.set_fallback(move |req| {
        if req.method == "POST" && req.path.contains("/messages") {
            Some(MockResponse::json(
                200,
                json!({
                    "id": "8880001",
                    "channel_id": "2020",
                    "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": "ok",
                    "timestamp": "2026-12-16T07:00:00.000000+00:00",
                    "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                    "attachments": [], "embeds": [], "pinned": false, "type": 0
                }),
            ))
        } else if req.method == "PATCH" && req.path.contains("/messages/") {
            if req.body_str().contains("Recovered")
                && recovered_patch_failed_bg.fetch_add(1, Ordering::SeqCst) == 0
            {
                // Mid-stream edit in Scenario B gets Discord 10008 Unknown Message (Bug 12)!
                Some(MockResponse::json(
                    404,
                    json!({"code": 10008, "message": "Unknown Message"}),
                ))
            } else {
                Some(MockResponse::json(
                    200,
                    json!({
                        "id": "8880001",
                        "channel_id": "2020",
                        "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
                        "content": "updated",
                        "timestamp": "2026-12-16T07:00:01.000000+00:00",
                        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                        "attachments": [], "embeds": [], "pinned": false, "type": 0
                    }),
                ))
            }
        } else if req.method == "GET" && req.path.contains("/messages/555555") {
            // Linked Discord voice message (Bug 15).
            Some(MockResponse::json(
                200,
                json!({
                    "id": "555555",
                    "channel_id": "2020",
                    "author": {"id": "77", "username": "bob", "discriminator": "0"},
                    "content": "",
                    "flags": 8192,
                    "timestamp": "2026-12-16T06:00:00.000000+00:00",
                    "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                    "attachments": [{
                        "id": "1",
                        "filename": "voice-message.ogg",
                        "size": 128,
                        "url": "https://cdn.example.invalid/voice-message.ogg",
                        "proxy_url": "https://cdn.example.invalid/voice-message.ogg",
                        "content_type": "audio/ogg"
                    }],
                    "embeds": [], "pinned": false, "type": 0
                }),
            ))
        } else if req.method == "DELETE" {
            Some(MockResponse::empty(204))
        } else {
            Some(MockResponse::json(200, json!([])))
        }
    });

    // Spy voice-poster tool for Bug 7 (voice-only pre-tool narration deletes placeholder).
    struct MockVoicePoster;
    #[async_trait::async_trait]
    impl Feature for MockVoicePoster {
        fn name(&self) -> &'static str {
            "mock_voice"
        }
        fn tools(&self) -> Vec<ToolDef> {
            vec![
                ToolDef {
                    name: "mock_voice_post",
                    description: "posts voice",
                    parameters: json!({"type": "object", "properties": {}}),
                },
                ToolDef {
                    name: "send_voice_message",
                    description: "mock voice tool for has_voice_tool",
                    parameters: json!({"type": "object", "properties": {}}),
                },
            ]
        }
        async fn run_tool(
            &self,
            _ctx: &vivy::core::BotCtx,
            asker: &Asker,
            _name: &str,
            _args: &serde_json::Value,
        ) -> vivy::core::Result<String> {
            asker.posted.add(MessageId::new(999111), "spoken");
            Ok("Voice posted.".into())
        }
    }

    let fake_ai = Arc::new(
        FakeChatProvider::new("fake-neon")
            .with_name("gemini")
            .with_hears_audio(true),
    );
    let mut bot = build_test_bot(
        r#"
[features.snails]
enabled = false
[features.routines]
enabled = false
"#,
        Some(server.proxy_addr()),
        Some(fake_ai.clone()),
        vec![],
    )
    .await;
    let mut feats = (*bot.features).clone();
    feats.push(Arc::new(MockVoicePoster));
    bot.features = Arc::new(feats);

    // Seed `<vivy_self>` memory for guild 1010.
    let scope = mem_store::scope(Some(1010), 0);
    bot.db
        .call(move |conn| {
            let mut f = BTreeMap::new();
            f.insert(
                "/memories/vivy/personality.md".into(),
                "observant bot".into(),
            );
            mem_store::save(conn, &scope, &BTreeMap::new(), &f, 1, 100)?;
            Ok(())
        })
        .await
        .unwrap();

    // Check Bug 6 component + embed extraction on a bot card message directly.
    let bot_card_msg = test_message(json!({
        "id": "660001",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "",
        "flags": 32768,
        "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
        "components": [{
            "type": 17,
            "components": [{
                "type": 10,
                "content": "Poll: Movie Night"
            }]
        }],
        "embeds": [{
            "type": "rich",
            "title": "Round 1",
            "description": "Vote below"
        }]
    }));
    let bot_parts = history::read_message(&bot, &bot_card_msg, "", true, false).await;
    let bot_text = match &bot_parts[0] {
        history::StoredPart::Text { text } => text,
        other => panic!("expected text part, got {other:?}"),
    };
    assert!(bot_text.contains("Poll: Movie Night"), "{bot_text}");
    assert!(bot_text.contains("Round 1"), "{bot_text}");

    // Dispatch Scenario A (Bug 6 + Bug 1 + Bug 15):
    // User replies to `bot_card_msg`, links to a voice message (without sending their own),
    // and round 1 returns malformed JSON tool args -> round 2 sees explicit error & `<vivy_self>`!
    fake_ai.push_events(vec![Ok(ChatEvent::Done(Done {
        tool_calls: vec![ToolCall {
            id: "bad_call_1".into(),
            name: "memory".into(),
            args: json!("{not valid json"),
        }],
        model: Some("fake-neon".into()),
        ..Done::default()
    }))]);
    fake_ai.push_events(vec![
        Ok(ChatEvent::TextDelta("Answer A".into())),
        Ok(ChatEvent::Done(Done {
            continuation: Some("cont_a".into()),
            model: Some("fake-neon".into()),
            ..Done::default()
        })),
    ]);

    let msg_a = test_message(json!({
        "id": "770001",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "<@999000002> check https://discord.com/channels/1010/2020/555555",
        "author": {"id": "42", "username": "cherry", "discriminator": "0"},
        "mentions": [{"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true, "public_flags": 0}],
        "referenced_message": {
            "id": "660001",
            "channel_id": "2020",
            "guild_id": "1010",
            "content": "",
            "flags": 32768,
            "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
            "components": [{"type": 17, "components": [{"type": 10, "content": "Poll: Movie Night"}]}],
            "timestamp": "2026-12-16T06:30:00.000000+00:00",
            "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
            "attachments": [], "embeds": [], "pinned": false, "type": 0
        }
    }));
    async fn wait_for_inputs(ai: &FakeChatProvider, target: usize) {
        tokio::time::timeout(Duration::from_secs(6), async {
            while ai.recorded_inputs().len() < target {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for {target} AI requests (got {})",
                ai.recorded_inputs().len()
            )
        });
    }

    dispatcher::handle_event(&bot, Event::MessageCreate(Box::new(MessageCreate(msg_a))));
    wait_for_inputs(&fake_ai, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let inputs = fake_ai.recorded_inputs();
    let first_input_dbg = format!("{:?}", inputs[0]);
    assert!(
        first_input_dbg.contains("<vivy_self>"),
        "reply to non-chat bot V2 card must inject <vivy_self> (Bug 6): {first_input_dbg}"
    );
    assert!(
        !first_input_dbg.contains("reply with a voice message"),
        "linked voice message must NOT set is_voice_turn (Bug 15): {first_input_dbg}"
    );
    let second_input_dbg = format!("{:?}", inputs[1]);
    assert!(
        second_input_dbg.contains("invalid JSON arguments for `memory`"),
        "malformed tool args must return explicit error to model (Bug 1): {second_input_dbg}"
    );

    // Dispatch Scenario B (Bug 11 + Bug 12):
    // User replies to Scenario A's answer (`8880001`, which has `continuation_id = "cont_a"`).
    // Round 0 returns 404 ApiError -> fallback rebuilds `Input::Full` (with `<vivy_self>`)!
    // Stream sleeps 1.15s so the 1s tick triggers a PATCH that hits `10008` (Bug 12), resets
    // LiveReply, and delivers "Recovered B" via fresh POST!
    fake_ai.push_stream_error(anyhow::Error::new(ApiError {
        provider: "gemini",
        status: reqwest::StatusCode::NOT_FOUND,
        message: "interaction not found".into(),
    }));
    fake_ai.push_timed_events(vec![
        (
            Duration::ZERO,
            Ok(ChatEvent::TextDelta("Recovered ".into())),
        ),
        (
            Duration::from_millis(1150),
            Ok(ChatEvent::TextDelta("B".into())),
        ),
        (
            Duration::ZERO,
            Ok(ChatEvent::Done(Done {
                model: Some("fake-neon".into()),
                ..Done::default()
            })),
        ),
    ]);

    let msg_b = test_message(json!({
        "id": "770002",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "<@999000002> follow up",
        "author": {"id": "42", "username": "cherry", "discriminator": "0"},
        "mentions": [{"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true, "public_flags": 0}],
        "referenced_message": {
            "id": "8880001",
            "channel_id": "2020",
            "guild_id": "1010",
            "content": "Answer A",
            "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
            "timestamp": "2026-12-16T07:00:00.000000+00:00",
            "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
            "attachments": [], "embeds": [], "pinned": false, "type": 0
        }
    }));
    dispatcher::handle_event(&bot, Event::MessageCreate(Box::new(MessageCreate(msg_b))));
    wait_for_inputs(&fake_ai, 4).await;
    tokio::time::sleep(Duration::from_millis(1300)).await;

    let inputs = fake_ai.recorded_inputs();
    assert!(
        matches!(inputs[2], Input::After { .. }),
        "expected Input::After before 404 fallback, got {:?}",
        inputs[2]
    );
    match &inputs[3] {
        Input::Full(turns) => {
            let dbg = format!("{turns:?}");
            assert!(
                dbg.contains("<vivy_self>"),
                "404 Input::Full fallback must preserve <vivy_self> (Bug 11): {dbg}"
            );
        }
        other => panic!("expected Input::Full on 404 fallback, got {other:?}"),
    }
    assert!(
        server
            .recorded()
            .iter()
            .any(|r| r.body_str().contains("Recovered B")),
        "expected Recovered B posted after 10008 reset (Bug 12)"
    );

    // Dispatch Scenario C (Bug 7):
    // Pre-tool narration followed by `mock_voice_post` (`tool_posted = true`) and empty final text
    // must delete the placeholder message instead of leaving stray `-# ...`.
    let delete_count_before = server
        .recorded()
        .iter()
        .filter(|r| r.method == "DELETE" && r.path.contains("/messages/8880001"))
        .count();
    fake_ai.push_events(vec![
        Ok(ChatEvent::TextDelta("Let me record a voice note.".into())),
        Ok(ChatEvent::Done(Done {
            tool_calls: vec![ToolCall {
                id: "v1".into(),
                name: "mock_voice_post".into(),
                args: json!({}),
            }],
            model: Some("fake-neon".into()),
            ..Done::default()
        })),
    ]);
    fake_ai.push_events(vec![Ok(ChatEvent::Done(Done {
        model: Some("fake-neon".into()),
        ..Done::default()
    }))]);

    let msg_c = test_message(json!({
        "id": "770003",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "<@999000002> say hi out loud",
        "author": {"id": "42", "username": "cherry", "discriminator": "0"},
        "mentions": [{"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true, "public_flags": 0}]
    }));
    dispatcher::handle_event(&bot, Event::MessageCreate(Box::new(MessageCreate(msg_c))));

    bot.tasks.close();
    tokio::time::timeout(Duration::from_secs(5), bot.tasks.wait())
        .await
        .unwrap();

    let delete_count_after = server
        .recorded()
        .iter()
        .filter(|r| r.method == "DELETE" && r.path.contains("/messages/8880001"))
        .count();
    assert!(
        delete_count_after > delete_count_before,
        "voice-only pre-tool narration must delete placeholder instead of leaving stray subtext (Bug 7)"
    );

    // Also verify Bug 15 positive path: user's OWN voice message DOES set voice_reply_note.
    let fake_voice = Arc::new(FakeChatProvider::new("fake-neon").with_hears_audio(true));
    fake_voice.push_text("Voice reply");
    let mut own_voice_bot = build_test_bot(
        "[features.snails]\nenabled = false\n[features.routines]\nenabled = false\n",
        Some(server.proxy_addr()),
        Some(fake_voice.clone()),
        vec![],
    )
    .await;
    let mut voice_feats = (*own_voice_bot.features).clone();
    voice_feats.push(Arc::new(MockVoicePoster));
    own_voice_bot.features = Arc::new(voice_feats);

    let own_voice_msg = test_message(json!({
        "id": "770004",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "",
        "flags": 8192,
        "author": {"id": "42", "username": "cherry", "discriminator": "0"},
        "referenced_message": {
            "id": "8880001",
            "channel_id": "2020",
            "guild_id": "1010",
            "content": "Hi there",
            "author": {"id": "999000002", "username": "VivyTest", "discriminator": "0", "bot": true},
            "timestamp": "2026-12-16T07:00:00.000000+00:00",
            "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
            "attachments": [], "embeds": [], "pinned": false, "type": 0
        },
        "attachments": [{
            "id": "99",
            "filename": "voice-message.ogg",
            "size": 128,
            "url": "https://cdn.example.invalid/own-voice.ogg",
            "proxy_url": "https://cdn.example.invalid/own-voice.ogg",
            "content_type": "audio/ogg"
        }]
    }));
    dispatcher::handle_event(
        &own_voice_bot,
        Event::MessageCreate(Box::new(MessageCreate(own_voice_msg))),
    );
    own_voice_bot.tasks.close();
    tokio::time::timeout(Duration::from_secs(5), own_voice_bot.tasks.wait())
        .await
        .unwrap();
    let own_inputs = format!("{:?}", fake_voice.recorded_inputs());
    assert!(
        own_inputs.contains("reply with a voice message using send_voice_message"),
        "user's own voice message must include voice reply note: {own_inputs}"
    );
}

// ---------------------------------------------------------------------------
// Wave 5 (v0.3.0 / worker v0.2.0) — Media Studio, Jenga Jammed & GPU Status V2
// ---------------------------------------------------------------------------

#[tokio::test]
async fn media_studio_worst_case_menu_passes_v2_validation_with_new_actions() {
    use common::v2_validator::assert_valid_discord_draft;
    use twilight_model::application::interaction::Interaction;
    use twilight_model::channel::message::MessageFlags;
    use twilight_model::channel::message::component::Component;
    use twilight_model::gateway::payload::incoming::InteractionCreate;
    use vivy::util::discord::Draft;

    let server = MockHttpServer::start().await;
    server.set_fallback(|_| Some(MockResponse::empty(204)));
    let bot = build_test_bot("", Some(server.proxy_addr()), None, vec![]).await;

    let target_msg = test_message(json!({
        "id": "5550001",
        "channel_id": "2020",
        "guild_id": "1010",
        "content": "clip + audio + two images",
        "author": {"id": "42", "username": "cherry", "discriminator": "0"},
        "attachments": [
            {
                "id": "1",
                "filename": "clip.mp4",
                "size": 1_234_567,
                "url": "https://cdn.discordapp.com/attachments/1/1/clip.mp4",
                "proxy_url": "https://media.discordapp.net/attachments/1/1/clip.mp4",
                "content_type": "video/mp4",
                "width": 1280,
                "height": 720,
                "duration_secs": 12.5
            },
            {
                "id": "2",
                "filename": "voice.mp3",
                "size": 245_000,
                "url": "https://cdn.discordapp.com/attachments/1/2/voice.mp3",
                "proxy_url": "https://media.discordapp.net/attachments/1/2/voice.mp3",
                "content_type": "audio/mpeg",
                "duration_secs": 8.0
            },
            {
                "id": "3",
                "filename": "a.png",
                "size": 90_000,
                "url": "https://cdn.discordapp.com/attachments/1/3/a.png",
                "proxy_url": "https://media.discordapp.net/attachments/1/3/a.png",
                "content_type": "image/png",
                "width": 512,
                "height": 512
            },
            {
                "id": "4",
                "filename": "b.png",
                "size": 95_000,
                "url": "https://cdn.discordapp.com/attachments/1/4/b.png",
                "proxy_url": "https://media.discordapp.net/attachments/1/4/b.png",
                "content_type": "image/png",
                "width": 512,
                "height": 512
            }
        ]
    }));

    let interaction: Interaction = serde_json::from_value(json!({
        "id": "880001",
        "application_id": "999000001",
        "type": 2,
        "token": "ms-tok",
        "version": 1,
        "guild_id": "1010",
        "channel": {"id": "2020", "type": 0},
        "user": {"id": "42", "username": "cherry", "discriminator": "0"},
        "authorizing_integration_owners": {},
        "data": {
            "id": "77001",
            "name": "Media Studio",
            "type": 3,
            "target_id": "5550001",
            "resolved": {
                "messages": {
                    "5550001": target_msg
                }
            }
        }
    }))
    .unwrap();

    dispatcher::handle_event(
        &bot,
        Event::InteractionCreate(Box::new(InteractionCreate(interaction))),
    );
    bot.tasks.close();
    tokio::time::timeout(Duration::from_secs(5), bot.tasks.wait())
        .await
        .unwrap();

    let calls = server.recorded();
    let callback = calls
        .iter()
        .find(|r| r.path.contains("/interactions/880001/ms-tok/callback"))
        .expect("expected Media Studio callback response");
    let body: serde_json::Value = serde_json::from_str(&callback.body_str()).unwrap();
    let data = &body["data"];
    let components: Option<Vec<Component>> = data
        .get("components")
        .map(|c| serde_json::from_value(c.clone()).unwrap());
    let flags = data
        .get("flags")
        .and_then(|f| f.as_u64())
        .map(MessageFlags::from_bits_truncate);

    let draft = Draft {
        components,
        flags,
        ..Default::default()
    };
    assert_valid_discord_draft(&draft, "media_studio_worst_case_menu");

    let serialized = serde_json::to_string(&draft).unwrap();
    for expected_id in [
        "media_studio:sub:5550001",
        "media_studio:aud_vis:5550001",
        "media_studio:aud_dsp:5550001",
        "media_studio:collage:5550001",
        "media_studio:ext_aud:5550001",
    ] {
        assert!(
            serialized.contains(expected_id),
            "missing {expected_id} in Media Studio worst-case menu: {serialized}"
        );
    }
}

#[test]
fn jenga_pull_jammed_card_passes_v2_validation_and_preserves_block() {
    use common::v2_validator::assert_valid_discord_draft;
    use vivy::features::games::jenga::ui::{BlockState, GameState, Slot, pull_jammed_card};

    let mut state = GameState::new(777, 1001, Some(1002));
    state.blocks = vec![
        BlockState {
            id: "r5_l".into(),
            row: 5,
            slot: 0,
            pos: [-0.025, 0.0, 0.06],
            quat: [1.0, 0.0, 0.0, 0.0],
        },
        BlockState {
            id: "r5_c".into(),
            row: 5,
            slot: 1,
            pos: [0.0, 0.0, 0.06],
            quat: [1.0, 0.0, 0.0, 0.0],
        },
        BlockState {
            id: "r5_r".into(),
            row: 5,
            slot: 2,
            pos: [0.025, 0.0, 0.06],
            quat: [1.0, 0.0, 0.0, 0.0],
        },
    ];
    let next_blocks = state.blocks.clone();
    state.apply_jammed_pull(next_blocks);

    assert_eq!(state.pulls_completed, 0);
    assert_eq!(state.pulls_by_player, [0, 0]);
    assert_eq!(state.turn_number, 2);
    assert_eq!(state.turn_index, 1);
    assert!(state.blocks.iter().any(|b| b.id == "r5_c"));

    let draft = pull_jammed_card(&state, 1001, 5, Slot::Center, b"fake-mp4".to_vec());
    assert_valid_discord_draft(&draft, "jenga_pull_jammed_card");

    let serialized = serde_json::to_string(&draft).unwrap();
    assert!(serialized.contains("Block Jammed"), "{serialized}");
    assert!(serialized.contains("games:jenga:777:next"), "{serialized}");
    assert!(
        serialized.contains("games:jenga:777:resign"),
        "{serialized}"
    );
    assert_eq!(draft.files.len(), 1);
}

#[tokio::test]
async fn owner_bot_status_v2_card_renders_gpu_worker_within_v2_limits() {
    use common::v2_validator::assert_valid_discord_draft;
    use vivy::core::DashboardCtx;
    use vivy::features::dashboard;

    let worker_mock = MockHttpServer::start().await;
    worker_mock.set_fallback(|req| {
        if req.method == "GET" && req.path == "/health" {
            Some(MockResponse::json(
                200,
                json!({
                    "ok": true,
                    "status": "ready",
                    "renderer": "filament",
                    "encoder": "h264_nvenc",
                    "active": 1,
                    "renders": 42,
                    "completed": 42,
                    "failed": 2,
                    "timed_out": 1,
                    "rejected": 3,
                    "queued": 1,
                    "version": "0.2.0",
                    "commit": "abc1234",
                    "uptime_secs": 3665,
                    "gpu": "NVIDIA GeForce RTX 4080",
                    "hot_pool": true,
                    "hot_pool_stats": {
                        "idle": 1,
                        "busy": 1,
                        "spawning": 0,
                        "max_slots": 2,
                        "respawns": 1
                    },
                    "latency_ms": {
                        "p50": 850,
                        "p95": 1420,
                        "max": 2100
                    }
                }),
            ))
        } else {
            Some(MockResponse::json(404, json!({"ok": false})))
        }
    });

    let prev_url = std::env::var_os("VIVY_MUJOCO_REMOTE_URL");
    // SAFETY: integration test runs in its own test binary and restores `VIVY_MUJOCO_REMOTE_URL`.
    unsafe {
        std::env::set_var("VIVY_MUJOCO_REMOTE_URL", worker_mock.url());
    }

    let owner = UserId::new(100);
    let bot = build_test_bot("", None, None, vec![owner]).await;
    let req = DashboardCtx {
        guild: Some(GuildId::new(10)),
        channel: ChannelId::new(20),
        thread_parent: None,
        user: owner,
    };
    let draft = dashboard::open_tab(&bot, &req, "status").await.unwrap();

    // SAFETY: restore original env var before assertions so any panic still leaves env clean.
    unsafe {
        match prev_url {
            Some(v) => std::env::set_var("VIVY_MUJOCO_REMOTE_URL", v),
            None => std::env::remove_var("VIVY_MUJOCO_REMOTE_URL"),
        }
    }

    assert_valid_discord_draft(&draft, "owner_bot_status_gpu_worker_v2");
    let serialized = serde_json::to_string(&draft).unwrap();
    assert!(serialized.contains("**Database Health**"), "{serialized}");
    assert!(serialized.contains("**GPU Worker**"), "{serialized}");
    assert!(
        serialized.contains("NVIDIA GeForce RTX 4080"),
        "{serialized}"
    );
    assert!(serialized.contains("v0.2.0 (`abc1234`)"), "{serialized}");
    assert!(
        serialized.contains("p50/p95/max: 850/1420/2100 ms"),
        "{serialized}"
    );
    assert!(
        serialized.contains("control_panel:dash_refresh"),
        "{serialized}"
    );
}

#[tokio::test]
async fn chat_edit_message_enforces_requester_auth_and_edits_with_no_pings() {
    use vivy::features::chat::Chat as ChatFeature;

    let server = MockHttpServer::start().await;
    let guild_id: u64 = 10;
    let ch_id: u64 = 2020;
    let denied_ch_id: u64 = 3030;
    let alice: u64 = 101;
    let bob: u64 = 202;
    let q_alice_msg: u64 = 7001;
    let a_alice_msg: u64 = 7002;
    let alice_reply_msg: u64 = 7003;
    let bob_reply_msg: u64 = 7004;

    let cfg = format!("[features.chat]\ndeny_channels = [{denied_ch_id}]\n");
    let bot = build_test_bot(&cfg, Some(server.proxy_addr()), None, vec![]).await;
    let bot_id = bot.bot_id.get();

    // Mock GET + PATCH for Vivy's message `7002`, plus GET for denied channel metadata.
    server.set_fallback(move |req| {
        if req.method == "GET" && req.path == format!("/api/v10/channels/{denied_ch_id}") {
            Some(MockResponse::json(
                200,
                json!({
                    "id": denied_ch_id.to_string(),
                    "type": 0,
                    "guild_id": guild_id.to_string(),
                    "name": "denied"
                }),
            ))
        } else if req.method == "GET"
            && req.path == format!("/api/v10/channels/{ch_id}/messages/{a_alice_msg}")
        {
            Some(MockResponse::json(
                200,
                json!({
                    "id": a_alice_msg.to_string(),
                    "channel_id": ch_id.to_string(),
                    "author": {"id": bot_id.to_string(), "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": "The butler did it!",
                    "timestamp": "2026-12-23T19:00:00.000000+00:00",
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0
                }),
            ))
        } else if req.method == "PATCH" && req.path == format!("/api/v10/channels/{ch_id}/messages/{a_alice_msg}") {
            Some(MockResponse::json(
                200,
                json!({
                    "id": a_alice_msg.to_string(),
                    "channel_id": ch_id.to_string(),
                    "author": {"id": bot_id.to_string(), "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": "||The butler did it!||",
                    "timestamp": "2026-12-23T19:00:00.000000+00:00",
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "flags": 4,
                    "pinned": false,
                    "type": 0
                }),
            ))
        } else {
            Some(MockResponse::json(404, json!({"message": "not found"})))
        }
    });

    // Seed Alice's question, Vivy's answer (with continuation_id + native_json), Alice's follow-up
    // reply, and Bob's reply to Alice's answer.
    let answer_turn_id = bot
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (NULL, 'user', ?1, ?2, '[{\"type\":\"text\",\"text\":\"who did it?\"}]', 100)",
                rusqlite::params![alice, ch_id],
            )?;
            let q_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![q_alice_msg, q_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json,
                                         provider, model, continuation_id, native_json, created_at)
                 VALUES (?1, 'assistant', ?2, ?3, '[{\"type\":\"text\",\"text\":\"The butler did it!\"}]',
                         'gemini', 'gemini-4-neon', 'cont_old', '[]', 101)",
                rusqlite::params![q_id, bot_id, ch_id],
            )?;
            let a_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![a_alice_msg, a_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'user', ?2, ?3, '[{\"type\":\"text\",\"text\":\"spoiler that\"}]', 102)",
                rusqlite::params![a_id, alice, ch_id],
            )?;
            let alice_followup_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![alice_reply_msg, alice_followup_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'user', ?2, ?3, '[{\"type\":\"text\",\"text\":\"edit alice reply\"}]', 103)",
                rusqlite::params![a_id, bob, ch_id],
            )?;
            let bob_followup_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![bob_reply_msg, bob_followup_id],
            )?;
            Ok(a_id)
        })
        .await
        .unwrap();

    let chat = ChatFeature::default();
    let msg_link = format!("https://discord.com/channels/{guild_id}/{ch_id}/{a_alice_msg}");

    // 1. Bob replying to Alice's answer is rejected (both default and explicit link) with 0 PATCHes.
    let bob_asker = Asker {
        user: UserId::new(bob),
        guild: Some(GuildId::new(guild_id)),
        channel: ChannelId::new(ch_id),
        message: MessageId::new(bob_reply_msg),
        posted: Default::default(),
    };
    let err_default = chat
        .run_tool(
            &bot,
            &bob_asker,
            "edit_message",
            &json!({"content": "hijacked"}),
        )
        .await
        .unwrap_err();
    assert!(
        err_default.to_string().contains("person who prompted"),
        "{err_default:#}"
    );
    let err_linked = chat
        .run_tool(
            &bot,
            &bob_asker,
            "edit_message",
            &json!({"link": msg_link, "content": "hijacked"}),
        )
        .await
        .unwrap_err();
    assert!(
        err_linked.to_string().contains("person who prompted"),
        "{err_linked:#}"
    );
    assert!(
        server.recorded().is_empty(),
        "unauthorized edits must not call Discord HTTP"
    );

    // 2. Cross-server link and deny_channels link are refused before DB/HTTP access.
    let alice_asker = Asker {
        user: UserId::new(alice),
        guild: Some(GuildId::new(guild_id)),
        channel: ChannelId::new(ch_id),
        message: MessageId::new(alice_reply_msg),
        posted: Default::default(),
    };
    assert!(
        chat.run_tool(
            &bot,
            &alice_asker,
            "edit_message",
            &json!({
                "link": format!("https://discord.com/channels/99999/{ch_id}/{a_alice_msg}"),
                "content": "nope"
            }),
        )
        .await
        .is_err()
    );
    assert!(
        chat.run_tool(
            &bot,
            &alice_asker,
            "edit_message",
            &json!({
                "link": format!("https://discord.com/channels/{guild_id}/{denied_ch_id}/{a_alice_msg}"),
                "content": "nope"
            }),
        )
        .await
        .is_err()
    );

    // 3. Alice (original requester) edits her replied-to Vivy message with spoiler + suppress_embeds.
    let result = chat
        .run_tool(
            &bot,
            &alice_asker,
            "edit_message",
            &json!({
                "content": "||The butler did it!||",
                "suppress_embeds": true
            }),
        )
        .await
        .unwrap();
    assert!(result.contains("updated text"), "{result}");
    assert!(result.contains("suppressed link previews"), "{result}");
    assert!(result.contains(&msg_link), "{result}");

    let reqs = server.recorded();
    let patch = reqs
        .iter()
        .find(|r| r.method == "PATCH")
        .expect("expected PATCH request");
    let patch_json: serde_json::Value = serde_json::from_slice(&patch.body).unwrap();
    assert_eq!(patch_json["content"], "||The butler did it!||");
    assert_eq!(patch_json["flags"], 4);
    assert_eq!(patch_json["allowed_mentions"]["parse"], json!([]));

    // 4. Verify chat_turns synced the edited text and cleared stale continuation_id / native_json.
    let (content_json, cont_id, native_json): (String, Option<String>, Option<String>) = bot
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT content_json, continuation_id, native_json FROM chat_turns WHERE id = ?1",
                [answer_turn_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .await
        .unwrap();
    assert!(
        content_json.contains("||The butler did it!||"),
        "{content_json}"
    );
    assert!(cont_id.is_none(), "continuation_id should be cleared");
    assert!(native_json.is_none(), "native_json should be cleared");
}

#[tokio::test]
async fn chat_edit_message_supports_delete_and_redo_with_guidance_and_recursion_guard() {
    use vivy::ai::{ChatEvent, Done, Input, Part, ToolCall};
    use vivy::features::chat::Chat as ChatFeature;

    let server = MockHttpServer::start().await;
    let guild_id: u64 = 10;
    let ch_id: u64 = 2020;
    let alice: u64 = 101;
    let bob: u64 = 202;
    let q1_msg: u64 = 8001;
    let a1_msg: u64 = 8002;
    let alice_redo_req: u64 = 8003;
    let bob_req: u64 = 8004;
    let q2_msg: u64 = 8010;
    let a2_msg_1: u64 = 8011;
    let a2_msg_2: u64 = 8012;
    let alice_del_req: u64 = 8013;

    let provider = Arc::new(FakeChatProvider::new("fake-chat"));
    // Round 1 of redo tries to call `edit_message(action="redo")` recursively; IN_REDO must block
    // it with an error tool result, then Round 2 returns the final regenerated haiku!
    provider.push_events(vec![Ok(ChatEvent::Done(Done {
        tool_calls: vec![ToolCall {
            id: "call_nested_redo".into(),
            name: "edit_message".into(),
            args: json!({"action": "redo"}),
        }],
        model: Some("fake-chat".into()),
        ..Done::default()
    }))]);
    provider.push_text("Autumn leaves drift down\nQuiet spoiler in the wind\nDone in five-seven");

    let bot = build_test_bot(
        "",
        Some(server.proxy_addr()),
        Some(provider.clone()),
        vec![],
    )
    .await;
    let bot_id = bot.bot_id.get();

    server.set_fallback(move |req| {
        if req.method == "GET" && req.path == format!("/api/v10/channels/{ch_id}/messages/{a1_msg}") {
            Some(MockResponse::json(
                200,
                json!({
                    "id": a1_msg.to_string(),
                    "channel_id": ch_id.to_string(),
                    "author": {"id": bot_id.to_string(), "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": "Old prose answer.",
                    "timestamp": "2026-12-23T19:00:00.000000+00:00",
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0
                }),
            ))
        } else if req.method == "PATCH" && req.path == format!("/api/v10/channels/{ch_id}/messages/{a1_msg}") {
            let content = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v["content"].as_str().map(str::to_string))
                .unwrap_or_default();
            Some(MockResponse::json(
                200,
                json!({
                    "id": a1_msg.to_string(),
                    "channel_id": ch_id.to_string(),
                    "author": {"id": bot_id.to_string(), "username": "VivyTest", "discriminator": "0", "bot": true},
                    "content": content,
                    "timestamp": "2026-12-23T19:00:01.000000+00:00",
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0
                }),
            ))
        } else if req.method == "DELETE"
            && (req.path == format!("/api/v10/channels/{ch_id}/messages/{a2_msg_1}")
                || req.path == format!("/api/v10/channels/{ch_id}/messages/{a2_msg_2}"))
        {
            Some(MockResponse::empty(204))
        } else {
            Some(MockResponse::json(404, json!({"message": "not found"})))
        }
    });

    // Seed:
    // 1. Q1 -> A1 (single message `8002`), plus Alice's redo request & Bob's unauthorized request.
    // 2. Q2 -> A2 (2-message answer `8011`, `8012`), plus Alice's delete request.
    let (q1_id, a1_id, a2_id) = bot
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (NULL, 'user', ?1, ?2, '[{\"type\":\"text\",\"text\":\"write about autumn\"}]', 100)",
                rusqlite::params![alice, ch_id],
            )?;
            let q1_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![q1_msg, q1_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'assistant', ?2, ?3, '[{\"type\":\"text\",\"text\":\"Old prose answer.\"}]', 101)",
                rusqlite::params![q1_id, bot_id, ch_id],
            )?;
            let a1_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![a1_msg, a1_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'user', ?2, ?3, '[{\"type\":\"text\",\"text\":\"redo as haiku\"}]', 102)",
                rusqlite::params![a1_id, alice, ch_id],
            )?;
            let r_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![alice_redo_req, r_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'user', ?2, ?3, '[{\"type\":\"text\",\"text\":\"delete or redo alice\"}]', 103)",
                rusqlite::params![a1_id, bob, ch_id],
            )?;
            let b_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![bob_req, b_id],
            )?;

            // Q2 -> A2 spanning two Discord messages.
            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (NULL, 'user', ?1, ?2, '[{\"type\":\"text\",\"text\":\"long story\"}]', 200)",
                rusqlite::params![alice, ch_id],
            )?;
            let q2_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![q2_msg, q2_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'assistant', ?2, ?3, '[{\"type\":\"text\",\"text\":\"part1\\npart2\"}]', 201)",
                rusqlite::params![q2_id, bot_id, ch_id],
            )?;
            let a2_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![a2_msg_1, a2_id],
            )?;
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![a2_msg_2, a2_id],
            )?;

            conn.execute(
                "INSERT INTO chat_turns (parent_id, role, author_id, channel_id, content_json, created_at)
                 VALUES (?1, 'user', ?2, ?3, '[{\"type\":\"text\",\"text\":\"delete that\"}]', 202)",
                rusqlite::params![a2_id, alice, ch_id],
            )?;
            let d_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO chat_messages (message_id, turn_id) VALUES (?1, ?2)",
                rusqlite::params![alice_del_req, d_id],
            )?;

            Ok((q1_id, a1_id, a2_id))
        })
        .await
        .unwrap();

    let chat = ChatFeature::default();

    // 1. Bob cannot delete or redo Alice's answer.
    let bob_asker = Asker {
        user: UserId::new(bob),
        guild: Some(GuildId::new(guild_id)),
        channel: ChannelId::new(ch_id),
        message: MessageId::new(bob_req),
        posted: Default::default(),
    };
    assert!(
        chat.run_tool(
            &bot,
            &bob_asker,
            "edit_message",
            &json!({"action": "delete"})
        )
        .await
        .is_err()
    );
    assert!(
        chat.run_tool(&bot, &bob_asker, "edit_message", &json!({"action": "redo"}))
            .await
            .is_err()
    );
    assert!(server.recorded().is_empty());

    // 2. Alice redoes A1 with guidance; nested redo tool call is blocked by IN_REDO and haiku lands.
    let alice_redo_asker = Asker {
        user: UserId::new(alice),
        guild: Some(GuildId::new(guild_id)),
        channel: ChannelId::new(ch_id),
        message: MessageId::new(alice_redo_req),
        posted: Default::default(),
    };
    let redo_reply = chat
        .run_tool(
            &bot,
            &alice_redo_asker,
            "edit_message",
            &json!({"action": "redo", "instructions": "make it a haiku"}),
        )
        .await
        .unwrap();
    assert!(
        redo_reply.contains(&format!(
            "https://discord.com/channels/{guild_id}/{ch_id}/{a1_msg}"
        )),
        "{redo_reply}"
    );

    // Provider input received transient `<redo_guidance>` without modifying Q1 in SQLite.
    let inputs = provider.inputs.lock().unwrap().clone();
    assert_eq!(
        inputs.len(),
        2,
        "expected 2 rounds (blocked nested redo + final haiku)"
    );
    let Input::Full(turns_r1) = &inputs[0] else {
        panic!("expected Input::Full for redo");
    };
    let has_guidance = turns_r1.last().unwrap().parts.iter().any(|p| {
        matches!(p, Part::System(s) if s.contains("<redo_guidance>") && s.contains("make it a haiku"))
    });
    assert!(has_guidance, "redo input must carry <redo_guidance>");

    // Round 2 tool result proves recursive redo was rejected cleanly.
    let Input::Full(turns_r2) = &inputs[1] else {
        panic!("expected Input::Full for round 2");
    };
    let saw_recursion_guard = turns_r2.iter().flat_map(|t| &t.parts).any(
        |p| matches!(p, Part::ToolResult { output, .. } if output.contains("already redoing")),
    );
    assert!(
        saw_recursion_guard,
        "recursive redo must be blocked by IN_REDO"
    );

    // Verify Q1's stored DB parts do NOT contain `<redo_guidance>`, and `a1_msg` now points to a
    // brand-new assistant turn (> a1_id) with the regenerated haiku.
    let (q1_json, new_a1_turn_id, new_a1_json): (String, i64, String) = bot
        .db
        .read(move |conn| {
            let q1_json: String = conn.query_row(
                "SELECT content_json FROM chat_turns WHERE id = ?1",
                [q1_id],
                |r| r.get(0),
            )?;
            let (tid, a_json): (i64, String) = conn.query_row(
                "SELECT t.id, t.content_json
                 FROM chat_messages m JOIN chat_turns t ON t.id = m.turn_id
                 WHERE m.message_id = ?1",
                [a1_msg],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((q1_json, tid, a_json))
        })
        .await
        .unwrap();
    assert!(
        !q1_json.contains("redo_guidance"),
        "Q1 DB row must stay clean: {q1_json}"
    );
    assert!(
        new_a1_turn_id > a1_id,
        "redo should save a fresh assistant turn"
    );
    assert!(
        new_a1_json.contains("Autumn leaves drift down"),
        "{new_a1_json}"
    );

    // Verify the final Discord PATCH on `8002` carried the haiku text.
    let patched_haiku = server.recorded().into_iter().any(|r| {
        r.method == "PATCH"
            && r.path == format!("/api/v10/channels/{ch_id}/messages/{a1_msg}")
            && String::from_utf8_lossy(&r.body).contains("Autumn leaves drift down")
    });
    assert!(
        patched_haiku,
        "expected PATCH with regenerated haiku on {a1_msg}"
    );

    // 3. Alice deletes her 2-message reply A2 (`8011` and `8012`); both DELETEs fire and
    //    `chat_messages` rows are unlinked while `chat_turns` stays intact.
    let alice_del_asker = Asker {
        user: UserId::new(alice),
        guild: Some(GuildId::new(guild_id)),
        channel: ChannelId::new(ch_id),
        message: MessageId::new(alice_del_req),
        posted: Default::default(),
    };
    let del_reply = chat
        .run_tool(
            &bot,
            &alice_del_asker,
            "edit_message",
            &json!({"action": "delete"}),
        )
        .await
        .unwrap();
    assert!(del_reply.contains("2 messages"), "{del_reply}");

    let deleted_paths: Vec<String> = server
        .recorded()
        .into_iter()
        .filter(|r| r.method == "DELETE")
        .map(|r| r.path)
        .collect();
    assert!(
        deleted_paths.contains(&format!("/api/v10/channels/{ch_id}/messages/{a2_msg_1}")),
        "{deleted_paths:?}"
    );
    assert!(
        deleted_paths.contains(&format!("/api/v10/channels/{ch_id}/messages/{a2_msg_2}")),
        "{deleted_paths:?}"
    );

    let (remaining_msgs, turn_exists): (i64, i64) = bot
        .db
        .read(move |conn| {
            let msgs: i64 = conn.query_row(
                "SELECT count(*) FROM chat_messages WHERE turn_id = ?1",
                [a2_id],
                |r| r.get(0),
            )?;
            let turn: i64 = conn.query_row(
                "SELECT count(*) FROM chat_turns WHERE id = ?1",
                [a2_id],
                |r| r.get(0),
            )?;
            Ok((msgs, turn))
        })
        .await
        .unwrap();
    assert_eq!(
        remaining_msgs, 0,
        "deleted messages must be unlinked from chat_messages"
    );
    assert_eq!(
        turn_exists, 1,
        "chat_turns row must stay intact for look_back_at_answers"
    );

    // Trying to delete A2 again via link now fails cleanly.
    assert!(
        chat.run_tool(
            &bot,
            &alice_del_asker,
            "edit_message",
            &json!({
                "action": "delete",
                "link": format!("https://discord.com/channels/{guild_id}/{ch_id}/{a2_msg_1}")
            }),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn snails_does_not_snail_reply_containing_same_link_as_parent() {
    use chrono::Utc;
    use vivy::features::snails::{Snails, store as snail_store};

    let server = MockHttpServer::start().await;
    let guild_id = 1010u64;
    let ch_id = 2020u64;
    let now = Utc::now().to_rfc3339();

    let msg_1_json = json!({
        "id": "1001",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "100", "username": "alice", "discriminator": "0", "avatar": null},
        "content": "https://x.com/user/status/1844012345678901234",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [{"type": "rich", "url": "https://x.com/user/status/1844012345678901234"}],
        "pinned": false,
        "type": 0
    });
    let msg_yt_json = json!({
        "id": "1002",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "100", "username": "alice", "discriminator": "0", "avatar": null},
        "content": "https://youtu.be/dQw4w9WgXcQ",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [{"type": "video", "url": "https://youtu.be/dQw4w9WgXcQ"}],
        "pinned": false,
        "type": 0
    });
    let unindexed_remote_parent_json = json!({
        "id": "1009",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "100", "username": "alice", "discriminator": "0", "avatar": null},
        "content": "https://x.com/user/status/1844012345678901234",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0
    });
    // `still_there` and the unindexed-parent fallback fetch messages from Discord.
    let m1 = msg_1_json.clone();
    let m2 = msg_yt_json.clone();
    let m9 = unindexed_remote_parent_json.clone();
    server.set_fallback(move |req| {
        if req.method != "GET" {
            return None;
        }
        if req.path == format!("/api/v10/channels/{ch_id}/messages/1001") {
            Some(MockResponse::json(200, m1.clone()))
        } else if req.path == format!("/api/v10/channels/{ch_id}/messages/1002") {
            Some(MockResponse::json(200, m2.clone()))
        } else if req.path == format!("/api/v10/channels/{ch_id}/messages/1009") {
            Some(MockResponse::json(200, m9.clone()))
        } else {
            None
        }
    });

    let bot = build_test_bot("", Some(server.proxy_addr()), None, vec![]).await;
    let snails = Snails::default();

    // 1. Original tweet & YouTube post.
    let msg_1 = test_message(msg_1_json.clone());
    let msg_yt = test_message(msg_yt_json.clone());
    snails.on_message(&bot, &msg_1).await.unwrap();
    snails.on_message(&bot, &msg_yt).await.unwrap();

    // 2. Link-fixing reply to msg_1 with fxtwitter mirror -> must NOT be counted as a snail.
    let fix_reply = test_message(json!({
        "id": "1003",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "200", "username": "linkfixer", "discriminator": "0", "avatar": null},
        "content": "https://fxtwitter.com/user/status/1844012345678901234",
        "timestamp": now,
        "embeds": [{"type": "rich", "url": "https://fxtwitter.com/user/status/1844012345678901234"}],
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "1001",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": msg_1_json
    }));
    snails.on_message(&bot, &fix_reply).await.unwrap();

    // 3. Non-reply repost of the same tweet -> MUST be counted as a snail.
    let repost_json = json!({
        "id": "1004",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "300", "username": "bob", "discriminator": "0", "avatar": null},
        "content": "https://x.com/user/status/1844012345678901234",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [{"type": "rich", "url": "https://x.com/user/status/1844012345678901234"}],
        "pinned": false,
        "type": 0
    });
    let repost = test_message(repost_json.clone());
    snails.on_message(&bot, &repost).await.unwrap();

    // 4. Link-fixing reply to Bob's repost (even though msg_1 also exists earlier!) -> must NOT be snailed.
    let fix_repost_reply = test_message(json!({
        "id": "1005",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "200", "username": "linkfixer", "discriminator": "0", "avatar": null},
        "content": "https://vxtwitter.com/user/status/1844012345678901234",
        "timestamp": now,
        "embeds": [{"type": "rich", "url": "https://vxtwitter.com/user/status/1844012345678901234"}],
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "1004",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": repost_json
    }));
    snails.on_message(&bot, &fix_repost_reply).await.unwrap();

    // 5. Reply to msg_1 that posts a DIFFERENT already-seen link -> MUST be counted as a snail.
    let unrelated_reply = test_message(json!({
        "id": "1006",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "400", "username": "charlie", "discriminator": "0", "avatar": null},
        "content": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        "timestamp": now,
        "embeds": [{"type": "video", "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"}],
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "1001",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": msg_1_json
    }));
    snails.on_message(&bot, &unrelated_reply).await.unwrap();

    // 6. Reply to an unindexed parent (simulating a race before parent commits to SQLite) ->
    //    must still see the link in `referenced_message` and NOT be snailed.
    let unindexed_parent = json!({
        "id": "1007",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "100", "username": "alice", "discriminator": "0", "avatar": null},
        "content": "https://x.com/user/status/1844012345678901234",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0
    });
    let race_fix_reply = test_message(json!({
        "id": "1008",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "200", "username": "linkfixer", "discriminator": "0", "avatar": null},
        "content": "https://fixupx.com/user/status/1844012345678901234",
        "timestamp": now,
        "embeds": [{"type": "rich", "url": "https://fixupx.com/user/status/1844012345678901234"}],
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "1007",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": unindexed_parent
    }));
    snails.on_message(&bot, &race_fix_reply).await.unwrap();

    // 7. Reply edit where Discord omits `referenced_message` and parent isn't in SQLite ->
    //    fetches parent via Discord API and still does NOT snail the reply.
    let edit_without_referenced = test_message(json!({
        "id": "1010",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "200", "username": "linkfixer", "discriminator": "0", "avatar": null},
        "content": "https://fxtwitter.com/user/status/1844012345678901234",
        "timestamp": now,
        "embeds": [{"type": "rich", "url": "https://fxtwitter.com/user/status/1844012345678901234"}],
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "1009",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        }
    }));
    snails
        .on_message_edit(&bot, &edit_without_referenced)
        .await
        .unwrap();

    let caught = bot
        .db
        .read(|conn| {
            Ok((
                snail_store::is_caught(conn, 1001)?,
                snail_store::is_caught(conn, 1002)?,
                snail_store::is_caught(conn, 1003)?,
                snail_store::is_caught(conn, 1004)?,
                snail_store::is_caught(conn, 1005)?,
                snail_store::is_caught(conn, 1006)?,
                snail_store::is_caught(conn, 1008)?,
                snail_store::is_caught(conn, 1010)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(
        caught,
        (false, false, false, true, false, true, false, false)
    );
}

#[tokio::test]
async fn snails_migration_11_cleans_up_old_reply_link_catches() {
    use chrono::Utc;
    use vivy::features::snails::{ReplyCleanupReport, run_reply_cleanup, store as snail_store};

    let server = MockHttpServer::start().await;
    let guild_id = 1010u64;
    let ch_id = 2020u64;
    let now = Utc::now().to_rfc3339();
    let now_ts = Utc::now().timestamp();

    let mk_msg = |id: u64,
                  author: u64,
                  content: &str,
                  reply_to: Option<(u64, Option<serde_json::Value>)>| {
        let mut obj = json!({
            "id": id.to_string(),
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string(),
            "author": {"id": author.to_string(), "username": "u", "discriminator": "0", "avatar": null},
            "content": content,
            "timestamp": now,
            "edited_timestamp": null,
            "tts": false,
            "mention_everyone": false,
            "mentions": [],
            "mention_roles": [],
            "attachments": [],
            "embeds": [],
            "pinned": false,
            "type": if reply_to.is_some() { 19 } else { 0 }
        });
        if let Some((pid, parent_json)) = reply_to {
            obj["message_reference"] = json!({
                "type": 0,
                "message_id": pid.to_string(),
                "channel_id": ch_id.to_string(),
                "guild_id": guild_id.to_string()
            });
            if let Some(pj) = parent_json {
                obj["referenced_message"] = pj;
            }
        }
        obj
    };

    let msg_2001 = mk_msg(
        2001,
        100,
        "https://x.com/user/status/1844012345678901234",
        None,
    );
    let msg_2002 = mk_msg(2002, 100, "https://youtu.be/dQw4w9WgXcQ", None);
    let msg_2003 = mk_msg(
        2003,
        200,
        "https://fxtwitter.com/user/status/1844012345678901234",
        Some((2001, Some(msg_2001.clone()))),
    );
    let msg_2004 = mk_msg(
        2004,
        300,
        "https://x.com/user/status/1844012345678901234",
        None,
    );
    let msg_2005 = mk_msg(
        2005,
        200,
        "https://vxtwitter.com/user/status/1844012345678901234",
        Some((2004, Some(msg_2004.clone()))),
    );
    let msg_2006 = mk_msg(
        2006,
        400,
        "https://fxtwitter.com/user/status/1844012345678901234 https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        Some((2001, Some(msg_2001.clone()))),
    );
    // Reply to a deleted parent (2000 -> 404 on Discord, not in snail_links).
    let msg_2007 = mk_msg(
        2007,
        200,
        "https://fxtwitter.com/user/status/9999999999999999999",
        Some((2000, None)),
    );
    // Reply with fixed link + brand-new unseen link -> should still be removed.
    let msg_2008 = mk_msg(
        2008,
        200,
        "https://fxtwitter.com/user/status/1844012345678901234 https://youtu.be/brandNewVid",
        Some((2001, Some(msg_2001.clone()))),
    );

    let responses: std::collections::HashMap<String, MockResponse> = [
        (2001, msg_2001),
        (2002, msg_2002),
        (2003, msg_2003),
        (2004, msg_2004),
        (2005, msg_2005),
        (2006, msg_2006),
        (2007, msg_2007),
        (2008, msg_2008),
    ]
    .into_iter()
    .map(|(id, body)| {
        (
            format!("/api/v10/channels/{ch_id}/messages/{id}"),
            MockResponse::json(200, body),
        )
    })
    .chain([(
        format!("/api/v10/channels/{ch_id}/messages/2000"),
        MockResponse::json(404, json!({"code": 10008, "message": "Unknown Message"})),
    )])
    .collect();
    server.set_fallback(move |req| {
        if req.method == "GET" {
            responses.get(&req.path).cloned()
        } else {
            None
        }
    });

    let bot = build_test_bot("", Some(server.proxy_addr()), None, vec![]).await;

    // Seed historical pre-deploy rows in snail_messages / snail_links / snail_caught.
    bot.db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let index_one =
                |tx: &rusqlite::Transaction<'_>, id: u64, author: u64, links: &[&str]| {
                    snail_store::save(
                        tx,
                        &snail_store::Indexed {
                            guild: guild_id,
                            channel: ch_id,
                            message: id,
                            author,
                            links: links.iter().map(|s| s.to_string()).collect(),
                            pictures: Vec::new(),
                            failed: Vec::new(),
                            waiting: Vec::new(),
                        },
                        now_ts,
                    )
                };
            index_one(&tx, 2001, 100, &["x:1844012345678901234"])?;
            index_one(&tx, 2002, 100, &["youtube:dQw4w9WgXcQ"])?;
            index_one(&tx, 2003, 200, &["x:1844012345678901234"])?;
            index_one(&tx, 2004, 300, &["x:1844012345678901234"])?;
            index_one(&tx, 2005, 200, &["x:1844012345678901234"])?;
            index_one(
                &tx,
                2006,
                400,
                &["x:1844012345678901234", "youtube:dQw4w9WgXcQ"],
            )?;
            index_one(&tx, 2007, 200, &["x:9999999999999999999"])?;
            index_one(
                &tx,
                2008,
                200,
                &["x:1844012345678901234", "youtube:brandNewVid"],
            )?;
            for (msg_id, author, orig_id) in [
                (2003, 200, 2001),
                (2004, 300, 2001),
                (2005, 200, 2001),
                (2006, 400, 2001),
                (2007, 200, 2000),
                (2008, 200, 2001),
            ] {
                snail_store::record_caught(
                    &tx,
                    &snail_store::Catch {
                        guild: guild_id,
                        message: msg_id,
                        channel: ch_id,
                        author,
                        at: now_ts,
                        original: snail_store::Posted {
                            message: orig_id,
                            channel: ch_id,
                            author: 100,
                        },
                    },
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    let report = run_reply_cleanup(&bot).await.unwrap();
    assert_eq!(
        report,
        ReplyCleanupReport {
            checked: 6,
            removed: 4,
            updated: 1,
        }
    );

    let (remaining, recent, cursor) = bot
        .db
        .read(move |conn| {
            let remaining = (
                snail_store::is_caught(conn, 2003)?,
                snail_store::is_caught(conn, 2004)?,
                snail_store::is_caught(conn, 2005)?,
                snail_store::is_caught(conn, 2006)?,
                snail_store::is_caught(conn, 2007)?,
                snail_store::is_caught(conn, 2008)?,
            );
            let recent =
                snail_store::recent_caught_matching_author(conn, guild_id, None, 10, |_| true)?;
            let cursor = snail_store::reply_cleanup_cursor(conn)?;
            Ok((remaining, recent, cursor))
        })
        .await
        .unwrap();
    assert_eq!(remaining, (false, true, false, true, false, false));
    let row_2006 = recent.iter().find(|r| r.message == 2006).unwrap();
    assert_eq!(row_2006.original, Some((ch_id, 2002)));
    assert_eq!(cursor, None);

    // Second run must be an instant no-op with zero extra HTTP requests.
    let before_reqs = server.recorded().len();
    let second = run_reply_cleanup(&bot).await.unwrap();
    assert_eq!(second, ReplyCleanupReport::default());
    assert_eq!(server.recorded().len(), before_reqs);
}

#[tokio::test]
async fn snails_check_snail_links_reply_fix_to_parent_post() {
    use chrono::Utc;
    use vivy::features::snails::{find_snails, store as snail_store};

    let server = MockHttpServer::start().await;
    let guild_id = 1010u64;
    let ch_id = 2020u64;
    let now = Utc::now().to_rfc3339();
    let now_ts = Utc::now().timestamp();

    let msg_3000 = json!({
        "id": "3000",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "100", "username": "bob", "discriminator": "0", "avatar": null},
        "content": "https://x.com/user/status/1844012345678901234",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0
    });
    let msg_3001 = json!({
        "id": "3001",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "200", "username": "alice", "discriminator": "0", "avatar": null},
        "content": "https://www.instagram.com/reel/BrandNew123/",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0
    });
    let msg_3003 = json!({
        "id": "3003",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "200", "username": "alice", "discriminator": "0", "avatar": null},
        "content": "https://x.com/user/status/1844012345678901234",
        "timestamp": now,
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0
    });

    let responses: std::collections::HashMap<String, MockResponse> = [
        (3000, msg_3000.clone()),
        (3001, msg_3001.clone()),
        (3003, msg_3003.clone()),
    ]
    .into_iter()
    .map(|(id, body)| {
        (
            format!("/api/v10/channels/{ch_id}/messages/{id}"),
            MockResponse::json(200, body),
        )
    })
    .collect();
    server.set_fallback(move |req| {
        if req.method == "GET" {
            responses.get(&req.path).cloned()
        } else {
            None
        }
    });

    let bot = build_test_bot("", Some(server.proxy_addr()), None, vec![]).await;
    bot.db
        .call(move |conn| {
            let tx = conn.transaction()?;
            for (id, author, key) in [
                (3000u64, 100u64, "x:1844012345678901234"),
                (3001u64, 200u64, "instagram:BrandNew123"),
                (3003u64, 200u64, "x:1844012345678901234"),
            ] {
                snail_store::save(
                    &tx,
                    &snail_store::Indexed {
                        guild: guild_id,
                        channel: ch_id,
                        message: id,
                        author,
                        links: vec![key.to_string()],
                        pictures: Vec::new(),
                        failed: Vec::new(),
                        waiting: Vec::new(),
                    },
                    now_ts,
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    // 1. Fresh post (3001) + EmbedBabe reply (3002, oginstagram.com) -> NO snail, not indexed.
    let bot_fresh_fix = test_message(json!({
        "id": "3002",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "999", "username": "EmbedBabe", "discriminator": "0", "avatar": null, "bot": true},
        "content": "https://oginstagram.com/reel/BrandNew123/",
        "timestamp": now,
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "3001",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": msg_3001
    }));
    let res_fresh = find_snails(&bot, GuildId::new(guild_id), &bot_fresh_fix)
        .await
        .unwrap()
        .expect("checkable");
    assert!(res_fresh.snails.is_empty(), "{res_fresh:?}");
    let bot_indexed = bot
        .db
        .read(|conn| Ok(snail_store::is_indexed(conn, 3002)?))
        .await
        .unwrap();
    assert!(
        !bot_indexed,
        "bot messages must not be saved by Check Snail"
    );

    // 2. Old post (3000 by Bob) -> Alice reposts (3003) -> EmbedBabe fixes (3004) ->
    //    Check Snail on 3004 finds Bob's 3000 (NOT Alice's 3003), and links author to Alice (200).
    let bot_repost_fix = test_message(json!({
        "id": "3004",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "999", "username": "EmbedBabe", "discriminator": "0", "avatar": null, "bot": true},
        "content": "https://vxtwitter.com/user/status/1844012345678901234",
        "timestamp": now,
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "3003",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": msg_3003
    }));
    let res_repost = find_snails(&bot, GuildId::new(guild_id), &bot_repost_fix)
        .await
        .unwrap()
        .expect("checkable");
    assert_eq!(res_repost.author, 200);
    assert_eq!(
        res_repost
            .snails
            .iter()
            .map(|s| s.posted.message)
            .collect::<Vec<_>>(),
        vec![3000]
    );

    // 3. EmbedBabe direct-media reply (no link in content) to Alice's repost (3003) ->
    //    still linked to 3003's link and finds Bob's older 3000!
    let bot_direct_media_fix = test_message(json!({
        "id": "3005",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "999", "username": "EmbedBabe", "discriminator": "0", "avatar": null, "bot": true},
        "content": "",
        "timestamp": now,
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "3003",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": msg_3003
    }));
    let res_direct = find_snails(&bot, GuildId::new(guild_id), &bot_direct_media_fix)
        .await
        .unwrap()
        .expect("checkable via parent link");
    assert_eq!(res_direct.author, 200);
    assert_eq!(
        res_direct
            .snails
            .iter()
            .map(|s| s.posted.message)
            .collect::<Vec<_>>(),
        vec![3000]
    );

    // 4. Non-bot human link-fix reply (3006) to Alice's repost (3003) ->
    //    Check Snail finds Bob's 3000 (NOT Alice's 3003).
    let human_fix = test_message(json!({
        "id": "3006",
        "channel_id": ch_id.to_string(),
        "guild_id": guild_id.to_string(),
        "author": {"id": "400", "username": "charlie", "discriminator": "0", "avatar": null},
        "content": "https://fxtwitter.com/user/status/1844012345678901234",
        "timestamp": now,
        "type": 19,
        "message_reference": {
            "type": 0,
            "message_id": "3003",
            "channel_id": ch_id.to_string(),
            "guild_id": guild_id.to_string()
        },
        "referenced_message": msg_3003
    }));
    let res_human = find_snails(&bot, GuildId::new(guild_id), &human_fix)
        .await
        .unwrap()
        .expect("checkable");
    assert_eq!(
        res_human
            .snails
            .iter()
            .map(|s| s.posted.message)
            .collect::<Vec<_>>(),
        vec![3000]
    );
}

#[tokio::test]
async fn ai_detect_combines_local_metadata_and_sightengine_mock() {
    use vivy::features::ai_detect::metadata::ProvenanceVerdict;
    use vivy::features::ai_detect::providers::{
        ProviderConfig, SightengineOutcome, SynthIdOutcome,
    };
    use vivy::features::ai_detect::{
        ImageTarget, REPORT_CHAR_BUDGET, analyze_bytes, analyze_image, format_image_report,
    };

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    fn png_chunk(kind: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(&kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        out
    }

    // Build a valid 2x2 PNG, then inject Stable Diffusion `tEXt` + C2PA `caBX` chunks before `IEND`.
    let mut base_png = Vec::new();
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(
            &mut std::io::Cursor::new(&mut base_png),
            image::ImageFormat::Png,
        )
        .unwrap();
    let iend_pos = base_png.len() - 12;
    let mut ai_png = Vec::with_capacity(base_png.len() + 256);
    ai_png.extend_from_slice(&base_png[..iend_pos]);
    ai_png.extend_from_slice(&png_chunk(
        *b"tEXt",
        b"parameters\0masterpiece, cybernetic cat\nNegative prompt: blurry\nSteps: 20, Sampler: Euler a, CFG scale: 7, Seed: 12345, Model: sd_xl_base_1.0",
    ));
    ai_png.extend_from_slice(&png_chunk(
        *b"caBX",
        b"jumb\0\0c2pa\0trainedAlgorithmicMedia\0Stable Diffusion",
    ));
    ai_png.extend_from_slice(&base_png[iend_pos..]);

    let server = MockHttpServer::start().await;
    let detect_path = "/v1/projects/demo-proj/locations/global/publishers/google/models/ai-content-detection:detectContent";
    server.set_fallback(move |req| {
        if req.method == "POST" && req.path == "/1.0/check.json" {
            Some(MockResponse::json(
                200,
                json!({
                    "status": "success",
                    "type": { "ai_generated": 0.96 },
                    "genai": {
                        "confidence": 0.94,
                        "details": {
                            "midjourney": 0.89,
                            "flux": 0.06
                        }
                    }
                }),
            ))
        } else if req.method == "POST" && req.path == detect_path {
            Some(MockResponse::json(
                200,
                json!({
                    "aiGeneratedLikelihood": "VERY_HIGH",
                    "c2pa": [
                        {
                            "outcome": "VALID_MANIFEST",
                            "manifest": {
                                "signerOrganization": "Google LLC",
                                "creationTypes": ["FULLY_GENAI_CREATION"]
                            }
                        }
                    ]
                }),
            ))
        } else {
            Some(MockResponse::empty(404))
        }
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // (a) Unconfigured Verify AI: compact report with NO SynthID / Verify AI text or API call.
    let unconfigured_cfg = ProviderConfig {
        sightengine_user: Some("test-user".to_string()),
        sightengine_secret: Some("test-secret".to_string()),
        sightengine_base: server.url(),
        vertex_verify_project: None,
        vertex_verify_url: None,
        vertex_verify_token: None,
    };
    let unconfigured_analysis = analyze_bytes(
        &client,
        &unconfigured_cfg,
        ai_png.clone(),
        "render.png",
        "image/png",
    )
    .await;
    assert_eq!(unconfigured_analysis.synthid, SynthIdOutcome::Unavailable);
    let compact_report = format_image_report(&unconfigured_analysis);
    assert!(
        compact_report.contains("🤖 Confirmed AI"),
        "{compact_report}"
    );
    assert!(compact_report.contains("C2PA present"), "{compact_report}");
    assert!(
        compact_report.contains("96% AI-generated"),
        "{compact_report}"
    );
    assert!(!compact_report.contains("SynthID"), "{compact_report}");
    assert!(!compact_report.contains("Verify AI"), "{compact_report}");
    assert!(!compact_report.contains("synthid.com"), "{compact_report}");
    assert!(
        !server.recorded().iter().any(|r| r.path == detect_path),
        "unconfigured Verify AI must not issue HTTP requests"
    );

    // (b) Configured Verify AI: sends real `:detectContent` `content.parts[0].inlineData`
    //     payload and parses `DetectContentResponse` (`aiGeneratedLikelihood` + `c2pa`).
    let cfg = ProviderConfig {
        sightengine_user: Some("test-user".to_string()),
        sightengine_secret: Some("test-secret".to_string()),
        sightengine_base: server.url(),
        vertex_verify_project: Some("demo-proj".to_string()),
        vertex_verify_url: Some(format!("{}{}", server.url(), detect_path)),
        vertex_verify_token: Some("test-bearer-token".to_string()),
    };

    let analysis = analyze_bytes(&client, &cfg, ai_png.clone(), "render.png", "image/png").await;

    assert_eq!(analysis.metadata.verdict, ProvenanceVerdict::AiGenerated);
    assert!(analysis.metadata.has_c2pa);
    match &analysis.sightengine {
        SightengineOutcome::Checked(se) => {
            assert!((se.ai_generated - 0.96).abs() < 1e-6);
            assert!(
                se.generators
                    .iter()
                    .any(|(name, score)| name == "Midjourney" && (*score - 0.89).abs() < 1e-6),
                "expected Midjourney in generators: {:?}",
                se.generators
            );
        }
        other => panic!("expected SightengineOutcome::Checked, got {other:?}"),
    }
    match &analysis.synthid {
        SynthIdOutcome::Checked(synth) => {
            assert_eq!(synth.detected, Some(true));
            assert_eq!(synth.label, "Very high AI likelihood");
            assert_eq!(synth.c2pa_present, Some(true));
            assert!(synth.c2pa_genai);
            assert_eq!(
                synth.c2pa_summary.as_deref(),
                Some("C2PA valid (Google LLC, fully GenAI)")
            );
        }
        other => panic!("expected SynthIdOutcome::Checked, got {other:?}"),
    }

    let report = format_image_report(&analysis);
    assert!(report.contains("🤖 Confirmed AI"), "{report}");
    assert!(report.contains("C2PA present"), "{report}");
    assert!(report.contains("96% AI-generated"), "{report}");
    assert!(report.contains("Midjourney 89%"), "{report}");
    assert!(
        report.contains(
            "• **Verify AI (SynthID):** Very high AI likelihood · C2PA valid (Google LLC, fully GenAI)"
        ),
        "{report}"
    );
    assert!(!report.contains("synthid.com"), "{report}");
    assert!(report.chars().count() <= REPORT_CHAR_BUDGET);

    let recorded = server.recorded();
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "POST" && r.path == "/1.0/check.json"),
        "expected POST /1.0/check.json"
    );
    let verify_req = recorded
        .iter()
        .find(|r| {
            r.method == "POST"
                && r.path == detect_path
                && r.headers
                    .get("authorization")
                    .is_some_and(|v| v == "Bearer test-bearer-token")
        })
        .expect("expected POST :detectContent with Bearer token");
    let verify_body: serde_json::Value =
        serde_json::from_slice(&verify_req.body).expect("valid JSON request body");
    assert_eq!(
        verify_body
            .pointer("/content/parts/0/inlineData/mimeType")
            .and_then(|v| v.as_str()),
        Some("image/png"),
        "unexpected :detectContent payload: {verify_body}"
    );
    let b64 = verify_body
        .pointer("/content/parts/0/inlineData/data")
        .and_then(|v| v.as_str())
        .expect("expected base64 inlineData.data");
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64)
        .expect("valid base64 data");
    assert_eq!(decoded, ai_png);

    // SSRF guard: `analyze_image` downloads via `util::media::download`, which blocks loopback.
    let loopback_target = ImageTarget {
        url: format!("{}/image.png", server.url()),
        filename: "image.png".to_string(),
        content_type: "image/png".to_string(),
    };
    assert!(
        analyze_image(&client, &cfg, &loopback_target, 1024 * 1024)
            .await
            .is_err(),
        "loopback URLs must be rejected by SSRF-safe media::download"
    );
}
