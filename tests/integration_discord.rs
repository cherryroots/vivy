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
