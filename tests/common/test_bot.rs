//! Reusable `TestBot` and `FakeChatProvider` wiring a full `BotCtx` with in-memory SQLite,
//! all migrations, all features, and optional local mock Discord HTTP proxy.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};
use twilight_model::id::Id;
use vivy::ai::{Ai, ChatEvent, ChatProvider, ChatRequest, Done, GeneratedFile};
use vivy::core::config::Config;
use vivy::core::db::Db;
use vivy::core::gateway::Gateway;
use vivy::core::interaction::FeatureCommand;
use vivy::core::{BotCtx, Timers};
use vivy::features;
use vivy::util::discord::{ApplicationId, Http, UserId};

/// Summary of a recorded `ChatRequest` captured by [`FakeChatProvider`].
#[derive(Debug, Clone)]
pub struct RecordedChatRequest {
    pub job: &'static str,
    pub answer_now: bool,
    pub cache_key: String,
    pub tool_count: usize,
}

/// Scripted fake `ChatProvider` for deterministic tool-loop and dispatcher integration tests.
pub struct FakeChatProvider {
    pub name: &'static str,
    pub model: String,
    pub requests: Mutex<Vec<RecordedChatRequest>>,
    pub scripts: Mutex<VecDeque<Vec<anyhow::Result<ChatEvent>>>>,
}

impl FakeChatProvider {
    pub fn new(model: &str) -> Self {
        Self {
            name: "fake",
            model: model.to_string(),
            requests: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::new()),
        }
    }

    pub fn push_text(&self, text: &str) {
        self.push_events(vec![
            Ok(ChatEvent::TextDelta(text.to_string())),
            Ok(ChatEvent::Done(Done {
                model: Some(self.model.clone()),
                ..Done::default()
            })),
        ]);
    }

    pub fn push_events(&self, events: Vec<anyhow::Result<ChatEvent>>) {
        self.scripts.lock().unwrap().push_back(events);
    }

    pub fn recorded_requests(&self) -> Vec<RecordedChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChatProvider for FakeChatProvider {
    fn name(&self) -> &'static str {
        self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn stream(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
        self.requests.lock().unwrap().push(RecordedChatRequest {
            job: request.job,
            answer_now: request.answer_now,
            cache_key: request.cache_key,
            tool_count: request.tools.len(),
        });
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![Ok(ChatEvent::Done(Done::default()))]);
        let (tx, rx) = mpsc::channel(script.len().max(1));
        tokio::spawn(async move {
            for ev in script {
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }

    async fn download_file(&self, _file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
        Ok(Vec::new())
    }
}

/// Builds a fully migrated `BotCtx` backed by in-memory SQLite and optional local HTTP proxy.
pub async fn build_test_bot(
    config_toml: &str,
    proxy_addr: Option<String>,
    provider: Option<Arc<dyn ChatProvider>>,
    app_owners: Vec<UserId>,
) -> BotCtx {
    let config = Arc::new(Config::parse(config_toml).expect("valid test config.toml"));
    let all_features = Arc::new(features::all());
    let db = Db::open_in_memory().await.expect("open in-memory db");
    let feats_for_mig = all_features.clone();
    db.call(move |conn| {
        vivy::migrate_all(conn, &feats_for_mig)?;
        Ok(())
    })
    .await
    .expect("apply all migrations");

    let mut http_builder = Http::builder()
        .token("Bot test-token".to_string())
        .ratelimiter(None);
    if let Some(proxy) = proxy_addr {
        http_builder = http_builder.proxy(proxy, true);
    }
    let http = Arc::new(http_builder.build());

    let mut commands = Vec::new();
    for feature in all_features.iter() {
        for command in feature.commands() {
            commands.push(FeatureCommand {
                feature: feature.name(),
                command,
            });
        }
    }

    let cache = Arc::new(
        DefaultInMemoryCache::builder()
            .resource_types(ResourceType::all() - ResourceType::MESSAGE)
            .build(),
    );
    let gateway = Arc::new(Gateway::new(Vec::new()));
    let (events, _) = broadcast::channel(100);
    let ai = Ai::new(provider, None, Vec::new(), Vec::new(), None, None);

    BotCtx {
        http,
        cache,
        gateway,
        application_id: ApplicationId::new(999_000_001),
        commands: Arc::new(commands),
        db,
        config,
        ai,
        web: reqwest::Client::new(),
        events,
        shutdown: CancellationToken::new(),
        tasks: TaskTracker::new(),
        timers: Timers::default(),
        features: all_features,
        bot_id: Id::new(999_000_002),
        bot_name: "VivyTest".to_string(),
        app_owners: Arc::new(app_owners),
        started_at: Utc::now(),
    }
}
