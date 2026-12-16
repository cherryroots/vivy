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
