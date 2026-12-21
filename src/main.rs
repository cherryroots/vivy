//! Vivy: load the config, open the database, connect to Discord, and hand events to the
//! features in `features::all()`.

use std::error::Error as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::Utc;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};
use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};
use twilight_gateway::error::ReceiveMessageErrorType;
use twilight_gateway::{
    Config as ShardConfig, Event, EventTypeFlags, Intents, Shard, StreamExt as _,
};

use vivy::core::config::Config;
use vivy::core::db::Db;
use vivy::core::gateway::{self, Gateway, Reconnects};
use vivy::core::interaction::FeatureCommand;
use vivy::core::logging::{self, LogLine};
use vivy::core::{BotCtx, Timers, dispatcher};
use vivy::util::discord::{ChannelId, GuildId, Http};
use vivy::util::env_key;
use vivy::{ai, features, migrate_all, util};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliAction {
    Run,
    CompactDb,
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<CliAction, String> {
    let extra: Vec<String> = args.into_iter().skip(1).collect();
    match extra.as_slice() {
        [] => Ok(CliAction::Run),
        [flag] if flag == "--compact-db" => Ok(CliAction::CompactDb),
        _ => Err(format!(
            "unknown arguments: {} (supported: --compact-db)",
            extra.join(" ")
        )),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let action = parse_cli_args(std::env::args()).map_err(anyhow::Error::msg)?;
    // Secrets come from `.env` (or the real environment). A missing file is fine.
    let _ = dotenvy::dotenv();
    let config_path = std::env::var("VIVY_CONFIG").unwrap_or_else(|_| "config.toml".into());
    let config = Config::load(Path::new(&config_path))?;
    if action == CliAction::CompactDb {
        let report = Db::compact_offline(Path::new(&config.database))?;
        let to_mb = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
        println!(
            "Compacted {}: {:.2} MB -> {:.2} MB | page_size: {} -> {} | pages: {} -> {} | freelist: {} -> {} | auto_vacuum={}",
            config.database,
            to_mb(report.before_bytes),
            to_mb(report.after_bytes),
            report.before_page_size,
            report.after_page_size,
            report.before_pages,
            report.after_pages,
            report.before_freelist,
            report.after_freelist,
            report.auto_vacuum,
        );
        return Ok(());
    }
    let _sentry_guard = vivy::util::telemetry::init_sentry("vivy");
    let log_queue = logging::init(&config.logging)?;

    if let Err(err) = run(config, log_queue).await {
        error!("startup failed: {err:#}");
        return Err(err);
    }
    Ok(())
}

async fn run(config: Config, log_queue: mpsc::Receiver<LogLine>) -> anyhow::Result<()> {
    let token =
        std::env::var("DISCORD_TOKEN").context("DISCORD_TOKEN is not set (put it in .env)")?;
    let config = Arc::new(config);
    let features = Arc::new(features::all());
    // Links from messages are downloaded with `media::safe_client` instead.
    let web = util::http::client_builder()
        .build()
        .context("creating the HTTP client")?;

    // Database: open, then run every owner's migrations.
    let db = Db::open(&config.database)
        .await
        .context("opening the database")?;
    let migration_features = features.clone();
    db.call(move |conn| {
        migrate_all(conn, &migration_features)?;
        Ok(())
    })
    .await
    .context("running migrations")?;
    info!("database {} is ready", config.database);
    let (ai, keep_warm) = ai_from_env(&config, &web, &db);
    // Made before the bot connects, so the bill reader below can report to it too.
    let timers = Timers::default();
    // Cancelled when the bot stops; tasks spawned on `tasks` are waited for then.
    let shutdown = CancellationToken::new();
    let tasks = TaskTracker::new();
    // Keeps chat's cached prompt from expiring between quiet stretches.
    if let Some(warm) = keep_warm {
        tasks.spawn(warm.run(timers.clone(), shutdown.clone()));
    }
    // Runs hourly WAL checkpoints / bounded incremental vacuum / daily PRAGMA optimize and
    // prunes expired Claude upload caches.
    spawn_db_maintenance(
        &tasks,
        timers.clone(),
        shutdown.clone(),
        db.clone(),
        ai.clone(),
    );
    // Sweeps expired unpinned published pages once an hour whenever pages hosting is active
    // (even if the `sandbox` feature is disabled and only `antigravity` or `[pages]` is set).
    if config.has_pages() {
        let store = util::pages::PageStore::from_config(&config);
        util::pages::spawn_cleanup(&tasks, timers.clone(), shutdown.clone(), store);
    }
    // With an Admin API key, a provider's spend comes from its real bill (see ai/spend.rs).
    // Google has no Admin API for the bill, so Gemini's spend is always the estimate.
    for spend in &ai.spends {
        let (var, billed) = match spend.provider() {
            "claude" => ("ANTHROPIC_ADMIN_KEY", config.ai.claude.billed_spend),
            "openai" => ("OPENAI_ADMIN_KEY", config.ai.openai.billed_spend),
            _ => continue,
        };
        let Some(admin_key) = env_key(var) else {
            continue;
        };
        if !billed {
            spend.set_admin_key(ai::AdminKey::Unused);
        } else if spend.provider() == "claude" {
            let billing = ai::claude::billing::Billing::new(web.clone(), admin_key);
            tasks.spawn(
                spend
                    .clone()
                    .follow_bill(billing, timers.clone(), shutdown.clone()),
            );
        } else {
            let billing = ai::openai::billing::Billing::new(web.clone(), admin_key);
            tasks.spawn(
                spend
                    .clone()
                    .follow_bill(billing, timers.clone(), shutdown.clone()),
            );
        }
    }

    // Discord's REST API, and who the bot is.
    let http = Arc::new(Http::new(token.clone()));
    let me = http
        .current_user()
        .await
        .context("logging in to Discord (is DISCORD_TOKEN right?)")?
        .model()
        .await?;
    let application = http
        .current_user_application()
        .await
        .context("reading the bot's Discord application")?
        .model()
        .await?;
    let application_id = application.id;
    let app_owners = vivy::core::ctx::app_owners_from_application(&application);

    // Slash commands, each remembering its feature so it only runs where that feature is on.
    let mut commands = Vec::new();
    for feature in features.iter() {
        for command in feature.commands() {
            commands.push(FeatureCommand {
                feature: feature.name(),
                command,
            });
        }
    }

    // The gateway connections. Message content and presences are privileged: both need
    // turning on in the Developer Portal.
    let intents = Intents::GUILDS
        | Intents::GUILD_MESSAGES
        | Intents::GUILD_MESSAGE_REACTIONS
        | Intents::GUILD_EMOJIS_AND_STICKERS
        | Intents::DIRECT_MESSAGES
        | Intents::DIRECT_MESSAGE_REACTIONS
        | Intents::MESSAGE_CONTENT
        | Intents::GUILD_PRESENCES;
    let shards: Vec<Shard> = twilight_gateway::create_recommended(
        &http,
        ShardConfig::new(token, intents),
        |_, builder| builder.build(),
    )
    .await
    .context("asking Discord how to connect")?
    .collect();
    let gateway = Arc::new(Gateway::new(
        shards.iter().map(|shard| shard.sender()).collect(),
    ));
    // What the gateway tells us about servers, channels, members and emoji. Messages
    // aren't kept: features fetch the ones they need.
    let cache = Arc::new(
        DefaultInMemoryCache::builder()
            .resource_types(
                ResourceType::CHANNEL
                    | ResourceType::EMOJI
                    | ResourceType::GUILD
                    | ResourceType::MEMBER
                    | ResourceType::PRESENCE
                    | ResourceType::ROLE
                    | ResourceType::USER,
            )
            .build(),
    );

    let (events, _) = broadcast::channel(100);
    let bot = BotCtx {
        http,
        cache,
        gateway,
        application_id,
        commands: Arc::new(commands),
        db,
        config: config.clone(),
        ai,
        web,
        events,
        shutdown: shutdown.clone(),
        tasks: tasks.clone(),
        timers,
        features: features.clone(),
        bot_id: me.id,
        bot_name: me.name.clone(),
        app_owners: Arc::new(app_owners),
        started_at: Utc::now(),
    };
    let log_shutdown = CancellationToken::new();
    let log_poster = match config.logging.log_channel {
        Some(channel) => Some(logging::spawn_discord_poster(
            bot.http.clone(),
            ChannelId::new(channel),
            log_queue,
            log_shutdown.clone(),
        )),
        None => {
            // Drop the receiver so DiscordLayer stops buffering lines when no log channel is set.
            drop(log_queue);
            None
        }
    };

    // One task per shard reads its events. The first Ready starts the features.
    let started = Arc::new(AtomicBool::new(false));
    info!("connecting to Discord");
    let mut shard_tasks = tokio::task::JoinSet::new();
    for (number, shard) in shards.into_iter().enumerate() {
        shard_tasks.spawn(run_shard(bot.clone(), shard, number, started.clone()));
    }

    // Run until Ctrl+C or SIGTERM, or until Discord refuses the connection for good (a
    // wrong token, or an intent that isn't turned on in the Developer Portal).
    let refused = tokio::select! {
        () = shutdown_signal() => false,
        _ = shard_tasks.join_next() => true,
    };
    if refused {
        error!("the Discord connection stopped and can't reconnect");
    }
    info!(target: "lifecycle", "🔴 **Shutting down**");
    // Tell background tasks and shards to stop, close the gateway first so no new events
    // arrive during the drain, then wait up to 10 seconds for in-flight tasks (the control
    // panel marks itself offline).
    shutdown.cancel();
    bot.gateway.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), shard_tasks.join_all()).await;
    tasks.close();
    if tokio::time::timeout(Duration::from_secs(10), tasks.wait())
        .await
        .is_err()
    {
        warn!("background tasks didn't stop within 10 seconds");
    }
    if let Err(err) = bot.db.shutdown().await {
        warn!("database shutdown failed: {err:#}");
    }
    // Cancel the Discord log poster last so shutdown logs and drain warnings are flushed.
    log_shutdown.cancel();
    if let Some(poster) = log_poster {
        let _ = tokio::time::timeout(Duration::from_secs(5), poster).await;
    }
    if refused {
        anyhow::bail!("the Discord connection stopped");
    }
    Ok(())
}

/// Reads one shard's events until the bot stops: the cache sees each one first, then the
/// dispatcher hands it to the features. The first Ready on any shard flips `started` and
/// runs [`on_first_ready`].
async fn run_shard(bot: BotCtx, mut shard: Shard, number: usize, started: Arc<AtomicBool>) {
    let mut reconnects = Reconnects::default();
    while let Some(item) = shard.next_event(EventTypeFlags::all()).await {
        let event = match item {
            Ok(event) => event,
            // Twilight tries again with a growing wait; a long outage gets a warning once
            // the bot is back (see `Reconnects`).
            Err(err) if matches!(err.kind(), ReceiveMessageErrorType::Reconnect) => {
                let cause = err.source().map(|e| format!(": {e}")).unwrap_or_default();
                info!("couldn't reconnect to Discord yet{cause}");
                continue;
            }
            Err(err) => {
                warn!("error from the Discord connection: {err}");
                continue;
            }
        };
        match &event {
            Event::GatewayClose(frame) => {
                if bot.shutdown.is_cancelled() {
                    break;
                }
                let reason = gateway::close_reason(frame.as_ref());
                if gateway::is_fatal(frame.as_ref()) {
                    error!("Discord closed the connection for good: {reason}");
                } else {
                    // Routine: Discord does this every few hours and Twilight resumes.
                    info!("Discord closed the connection ({reason}), reconnecting");
                    if let Some(drops) = reconnects.dropped(Instant::now()) {
                        warn!(
                            "Discord dropped the connection {drops} times in the last hour \
(last: {reason})"
                        );
                    }
                }
            }
            Event::Ready(_) | Event::Resumed => {
                // Resumed picks up where it left off; a new session (Ready) missed the
                // events in between.
                let how = match &event {
                    Event::Resumed => "",
                    _ => " with a new session",
                };
                match reconnects.back(Instant::now()) {
                    None => {}
                    Some(away) if gateway::long_away(away) => warn!(
                        "🔌 Reconnected to Discord{how} after {} minutes away",
                        away.as_secs().div_ceil(60)
                    ),
                    Some(_) => info!("🔌 Reconnected to Discord{how}"),
                }
            }
            _ => {}
        }
        bot.cache.update(&event);
        bot.gateway
            .record_latency(number, shard.latency().average());
        if let Event::Ready(ready) = &event
            && !started.swap(true, Ordering::SeqCst)
        {
            let guilds = ready.guilds.iter().map(|guild| guild.id).collect();
            let ready_bot = bot.clone();
            bot.tasks.clone().spawn(async move {
                on_first_ready(&ready_bot, guilds).await;
            });
        }
        dispatcher::handle_event(&bot, event);
    }
}

/// Runs once, when Discord first says we're connected: registers the slash commands, starts
/// delivering bot events, and starts every enabled feature. Then the 🟢 Started line.
async fn on_first_ready(bot: &BotCtx, guilds: Vec<GuildId>) {
    // Failing to register isn't worth stopping for: the ones from the last start keep working.
    if let Err(err) = register_commands(bot, &guilds).await {
        error!("{err:#}");
    }
    dispatcher::spawn_bot_events(bot);

    let mut started = Vec::new();
    for feature in bot.features.iter() {
        if !bot.gate(feature.name()).enabled {
            continue;
        }
        match feature.start(bot).await {
            Ok(()) => started.push(feature.name()),
            Err(err) => error!(feature = feature.name(), "failed to start: {err:#}"),
        }
    }

    info!(
        target: "lifecycle",
        "🟢 **Started** Vivy {} (`{}`) as {} · features: {}",
        vivy::core::VERSION,
        vivy::core::GIT_COMMIT,
        bot.bot_name,
        started.join(", "),
    );
}

/// Registers the slash commands globally, and removes per-server commands that voltgpt
/// registered under the same application, so they don't show up twice.
async fn register_commands(bot: &BotCtx, guilds: &[GuildId]) -> anyhow::Result<()> {
    let definitions: Vec<_> = bot
        .commands
        .iter()
        .map(|command| command.command.definition.clone())
        .collect();
    let interaction = bot.http.interaction(bot.application_id);
    interaction
        .set_global_commands(&definitions)
        .await
        .context("registering slash commands")?;
    for &guild in guilds {
        if let Err(err) = interaction.set_guild_commands(guild, &[]).await {
            warn!("couldn't clear old commands in server {guild}: {err}");
        }
    }
    Ok(())
}

/// Sets up the AI providers for chat: the one `provider` under `[ai]` names, and the
/// `fallback` one if it's set. Chat is off when the main provider's key is missing from
/// `.env`; a missing fallback key only means there's no fallback. Every other provider with
/// its key set is made too, for features that pick their own (the Hunger Games run on
/// OpenAI). With `OPENAI_TOKEN` set, pictures can be drawn too, whichever provider chats.
/// The AI services, and what keeps Claude's chat cache warm when that's on.
fn ai_from_env(
    config: &Config,
    web: &reqwest::Client,
    db: &Db,
) -> (ai::Ai, Option<ai::claude::KeepWarm>) {
    // Each provider's spend is tracked whether it's the main provider or the fallback.
    let claude_spend = ai::Spend::new(db.clone(), "claude", config.ai.claude.monthly_budget);
    let openai_spend = ai::Spend::new(db.clone(), "openai", config.ai.openai.monthly_budget);
    let gemini_spend = ai::Spend::new(db.clone(), "gemini", config.ai.gemini.monthly_budget);
    let openai_key = env_key("OPENAI_TOKEN");
    let gemini_key = env_key("GEMINI_API_KEY");
    let mut keep_warm = None;
    let chats_with =
        |provider| config.ai.provider == provider || config.ai.fallback == Some(provider);
    let key_name = |provider| match provider {
        ai::Provider::Claude => "ANTHROPIC_API_KEY",
        ai::Provider::Openai => "OPENAI_TOKEN",
        ai::Provider::Gemini => "GEMINI_API_KEY",
    };
    let mut make = |provider: ai::Provider| -> Option<Arc<dyn ai::ChatProvider>> {
        let name = key_name(provider);
        let Some(key) = env_key(name) else {
            warn!("{name} is not set in .env, so {provider:?} can't chat");
            return None;
        };
        Some(match provider {
            ai::Provider::Claude => {
                let claude = ai::Claude::new(
                    web.clone(),
                    key,
                    config.ai.claude.clone(),
                    Some(claude_spend.clone()),
                );
                // Only chat's cache is kept warm.
                if chats_with(provider) {
                    keep_warm = claude.keep_warm();
                }
                Arc::new(claude)
            }
            ai::Provider::Openai => Arc::new(ai::OpenAi::new(
                web.clone(),
                key,
                std::env::var("OPENAI_BASE").ok().as_deref(),
                config.ai.openai.clone(),
                Some(openai_spend.clone()),
            )),
            // Gemini can think for several minutes without sending anything on hard
            // questions; Google asks for a 15-minute timeout.
            ai::Provider::Gemini => Arc::new(ai::Gemini::new(
                util::http::client_builder()
                    .read_timeout(Duration::from_secs(15 * 60))
                    .build()
                    .unwrap_or_else(|_| web.clone()),
                key,
                config.ai.gemini.clone(),
                Some(gemini_spend.clone()),
            )),
        })
    };
    let main = make(config.ai.provider);
    let backup = config
        .ai
        .fallback
        .filter(|&fallback| fallback != config.ai.provider)
        .and_then(&mut make);
    // The providers that don't chat but have a key, for features that pick their own.
    let others: Vec<_> = [
        ai::Provider::Claude,
        ai::Provider::Openai,
        ai::Provider::Gemini,
    ]
    .into_iter()
    .filter(|&provider| !chats_with(provider) && env_key(key_name(provider)).is_some())
    .filter_map(&mut make)
    .collect();
    if let Some(main) = &main {
        info!("chat uses {} ({})", main.name(), main.model());
    }
    if let Some(backup) = &backup {
        info!("chat falls back to {} ({})", backup.name(), backup.model());
    }
    let images =
        openai_key.map(|key| ai::Images::new(web.clone(), key, Some(openai_spend.clone())));
    // Lyria 4 full-length songs can take up to a few minutes; Google recommends a 300s timeout.
    let music = gemini_key.map(|key| {
        ai::Music::new(
            util::http::client_builder()
                .read_timeout(Duration::from_secs(300))
                .build()
                .unwrap_or_else(|_| web.clone()),
            key,
            Some(gemini_spend.clone()),
        )
    });
    let mut spends = Vec::new();
    if chats_with(ai::Provider::Claude) {
        spends.push(claude_spend);
    }
    // OpenAI's key is used for pictures too, so its spend shows whenever the key is set.
    if chats_with(ai::Provider::Openai) || images.is_some() {
        spends.push(openai_spend);
    }
    // Gemini's key is used for Lyria music too, so its spend shows whenever the key is set.
    if chats_with(ai::Provider::Gemini) || music.is_some() {
        spends.push(gemini_spend);
    }
    let ai = ai::Ai::new(main, backup, others, spends, images, music);
    (ai, keep_warm)
}

const DB_MAINTENANCE_EVERY: Duration = Duration::from_secs(60 * 60);
const OPTIMIZE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

fn spawn_db_maintenance(
    tasks: &TaskTracker,
    timers: Timers,
    shutdown: CancellationToken,
    db: Db,
    ai: ai::Ai,
) {
    let timer = timers.add("DB maintenance", "hourly");
    tasks.spawn(async move {
        let mut last_optimize = Instant::now();
        loop {
            timer.sleeping(DB_MAINTENANCE_EVERY);
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(DB_MAINTENANCE_EVERY) => {}
            }
            if shutdown.is_cancelled() {
                return;
            }
            timer.running();
            let run_daily_optimize = last_optimize.elapsed() >= OPTIMIZE_EVERY;
            match db.maintain(run_daily_optimize).await {
                Ok(_) => {
                    if run_daily_optimize {
                        last_optimize = Instant::now();
                    }
                }
                Err(err) => warn!("hourly DB maintenance failed: {err:#}"),
            }
            ai.maintain_uploads().await;
        }
    });
}

/// Waits for Ctrl+C, or SIGTERM from `systemctl stop`.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_has_no_unknown_keys_or_warnings() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        features::check_all_settings(&config).unwrap();

        let warned = config.warned_keys();
        assert!(
            warned.is_empty(),
            "unknown keys in config.example.toml: {warned:?}"
        );

        let all = features::all();
        let names: Vec<&str> = all.iter().map(|f| f.name()).collect();
        // `config.example.toml` intentionally leaves `admins = []` for the user to fill in.
        let warnings: Vec<String> = config
            .startup_warnings(&names)
            .into_iter()
            .filter(|w| !w.contains("`admins` is empty"))
            .collect();
        assert!(
            warnings.is_empty(),
            "unexpected warnings for config.example.toml: {warnings:?}"
        );
    }

    #[test]
    fn all_migrations_apply_cleanly() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        vivy::core::db::configure(&mut conn).unwrap();
        let features = features::all();

        let applied = migrate_all(&mut conn, &features).unwrap();
        assert!(applied > 0, "expected at least one migration to run");

        // Running migrations a second time should be a no-op.
        assert_eq!(migrate_all(&mut conn, &features).unwrap(), 0);
    }

    #[test]
    fn cli_args_accept_compact_db_and_reject_unknown_flags() {
        assert_eq!(parse_cli_args(["vivy".into()]).unwrap(), CliAction::Run);
        assert_eq!(
            parse_cli_args(["vivy".into(), "--compact-db".into()]).unwrap(),
            CliAction::CompactDb
        );
        assert!(parse_cli_args(["vivy".into(), "--unknown".into()]).is_err());
        assert!(parse_cli_args(["vivy".into(), "--compact-db".into(), "extra".into()]).is_err());
    }
}
