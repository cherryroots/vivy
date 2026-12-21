//! The status message: one picture, drawn again and posted over the old one every minute.
//!
//! Its ID is saved in `control_panel_state`, so after a restart the bot edits the same
//! message instead of posting a new one. The "Updated" line above the picture uses a
//! Discord timestamp (`<t:...:R>`), which Discord keeps counting up on its own: if the bot
//! dies without saying goodbye, the message visibly goes stale.
//!
//! Every 15 minutes the numbers are also saved for the picture's graphs (`history.rs`), and
//! the graphs' samples are read back then; between those, the same samples are drawn.
//! If the picture can't be drawn, the message shows the same information as an embed.

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::OptionalExtension;
use tokio::sync::Notify;
use tracing::{info, warn};
use twilight_model::channel::message::Embed;
use twilight_model::channel::message::component::{ButtonStyle, Component};
use twilight_util::builder::embed::EmbedBuilder;

use super::history::{self, History};
use super::render::{
    self, AiView, Dashboard, FeatureView, ProviderSpend, SpendView, human_duration,
};
use crate::ai::{self, AdminKey, Spend, display_name};
use crate::core::db::DbHealth;
use crate::core::logging::error_stats;
use crate::core::timers::TimerState;
use crate::core::{BotCtx, GIT_COMMIT, Panel, Result, VERSION};
use crate::util::discord::{
    ChannelId, Draft, MessageId, VIVY_TEAL, button, buttons, dashboard_back_button, emoji,
    error_code, field, is_network_error, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::mujoco::{self, RemoteHealth, RemoteWorkerStats};
use crate::util::{shorten, svg};

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE control_panel_state (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );",
    // 2: numbers over time for the status picture's graphs, see `history.rs`.
    "CREATE TABLE control_panel_samples (
        name TEXT NOT NULL,
        at INTEGER NOT NULL,
        value REAL NOT NULL,
        PRIMARY KEY (name, at)
    );",
    // 3: speed up `WHERE at >= ?` and `DELETE ... WHERE at < ?` in `history.rs`.
    "CREATE INDEX IF NOT EXISTS idx_control_panel_samples_at ON control_panel_samples (at);",
];

/// Network failures in a row (one per update, so about a minute apart) before the status
/// message warns about them.
const NETWORK_TRIES: u32 = 5;

const GREEN: u32 = 0x2ecc71;
const RED: u32 = 0xe74c3c;

/// What the status message shows: a picture, or the embed when drawing it failed.
/// `content` is the text above it.
struct Status {
    content: String,
    /// The file name and the PNG.
    picture: Option<(String, Vec<u8>)>,
    embed: Option<Embed>,
    components: Vec<Component>,
}

/// Interactive admin-gated buttons on the online status message.
pub(super) fn status_buttons(has_last_error: bool) -> Vec<Component> {
    let mut row =
        vec![button("control_panel:refresh", "Refresh", ButtonStyle::Secondary).emoji(emoji("🔄"))];
    if has_last_error {
        row.push(
            button(
                "control_panel:last_error",
                "Full last error",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🔍")),
        );
    }
    vec![buttons(row)]
}

/// Short one-line bot health summary for `/dashboard` (Owner-only).
pub(super) fn owner_summary_line(ctx: &BotCtx) -> String {
    let uptime = human_duration(Utc::now() - ctx.started_at);
    let errors = error_stats();
    format!("Up {uptime} · {} errors (1h)", errors.last_hour)
}

/// Persistent `sysinfo::System` handle so process memory refreshes don't re-probe all of
/// `/proc` every refresh tick.
static SYS: LazyLock<Mutex<sysinfo::System>> = LazyLock::new(|| Mutex::new(sysinfo::System::new()));

/// Renders the ephemeral Components V2 Owner Bot Status screen for `/dashboard`.
pub(super) async fn render_owner_status_v2(ctx: &BotCtx) -> Draft {
    render_owner_status_v2_with_notice(ctx, None).await
}

/// Renders the Owner Bot Status screen bypassing the GPU worker `/health` TTL cache.
pub(super) async fn render_owner_status_v2_fresh(ctx: &BotCtx) -> Draft {
    let (d, db_health, gpu_worker) = gather_owner_with_freshness(ctx, true).await;
    build_owner_status_v2(&d, db_health.as_ref(), gpu_worker.as_ref(), None)
}

/// Renders the Owner Bot Status screen with an optional status notice banner (e.g. after
/// running online DB checkpoint & optimize).
pub(super) async fn render_owner_status_v2_with_notice(
    ctx: &BotCtx,
    notice: Option<&str>,
) -> Draft {
    let (d, db_health, gpu_worker) = gather_owner_with_freshness(ctx, false).await;
    build_owner_status_v2(&d, db_health.as_ref(), gpu_worker.as_ref(), notice)
}

async fn gather_owner_with_freshness(
    ctx: &BotCtx,
    fresh: bool,
) -> (Dashboard, Option<DbHealth>, Option<RemoteWorkerStats>) {
    tokio::join!(
        gather(ctx),
        async { ctx.db.health_snapshot(ctx.db.path()).await.ok() },
        async {
            if fresh {
                mujoco::remote_stats_fresh().await
            } else {
                mujoco::remote_stats().await
            }
        }
    )
}

fn format_footprint_size(bytes: u64) -> String {
    if bytes >= 102_400 {
        format!("{:.1} MB", megabytes(bytes))
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

fn build_owner_status_v2(
    d: &Dashboard,
    db_health: Option<&DbHealth>,
    gpu_worker: Option<&RemoteWorkerStats>,
    notice: Option<&str>,
) -> Draft {
    let latency = d
        .latency_ms
        .filter(|ms| ms.is_finite())
        .map_or("–".to_string(), |ms| format!("{ms:.0} ms"));
    let ram = d
        .memory_mb
        .filter(|mb| mb.is_finite())
        .map_or("–".to_string(), |mb| format!("{mb:.1} MB"));
    let mut lines = vec![format!("## 👑 {} Status", d.bot_name)];
    if let Some(notice) = notice {
        lines.push(format!("> ✅ {notice}"));
    }
    lines.extend([
        format!(
            "**Uptime:** {} · **Version:** `{}` (`{}`) · **Servers:** {}",
            human_duration(d.uptime),
            VERSION,
            GIT_COMMIT,
            d.servers
        ),
        format!(
            "**Latency:** {latency} · **RAM:** {ram} · **DB:** {:.1} MB",
            d.database_mb
        ),
        format!(
            "**Errors:** {} (1h) · {} (24h)",
            d.errors.last_hour, d.errors.last_day
        ),
        format!(
            "**AI:** {}{}",
            if d.ai.as_ref().and_then(|a| a.fallback.as_ref()).is_some() {
                "⚠️ FALLBACK · "
            } else {
                ""
            },
            ai_text(d.ai.as_ref()).replace('\n', " · ")
        ),
    ]);

    if let Some(h) = db_health {
        let free_pct = if h.page_count > 0 {
            (h.freelist_count as f64 / h.page_count as f64) * 100.0
        } else {
            0.0
        };
        let vacuum_mode = match h.auto_vacuum {
            0 => "NONE",
            1 => "FULL",
            2 => "INCREMENTAL",
            _ => "OTHER",
        };
        let p50_ms = h.latency.p50_us as f64 / 1000.0;
        let p95_ms = h.latency.p95_us as f64 / 1000.0;
        let max_ms = h.latency.max_us as f64 / 1000.0;
        lines.push("\n**Database Health**".to_string());
        lines.push(format!(
            "• DB: {:.1} MB · WAL: {:.1} MB",
            megabytes(h.main_bytes),
            megabytes(h.wal_bytes)
        ));
        lines.push(format!(
            "• Free: {:.1} MB ({free_pct:.1}%) · auto_vacuum={vacuum_mode}",
            megabytes(h.freelist_bytes)
        ));
        lines.push(format!(
            "• Reads: {} · Writes: {} · p50/p95/max: {p50_ms:.1}/{p95_ms:.1}/{max_ms:.1} ms · slow: {}",
            h.latency.reads, h.latency.writes, h.latency.slow_queries
        ));
        if !h.top_tables.is_empty() {
            let tables: Vec<String> = h
                .top_tables
                .iter()
                .take(5)
                .map(|t| format!("`{}` ({})", t.name, format_footprint_size(t.bytes)))
                .collect();
            lines.push(format!("• Top tables: {}", tables.join(", ")));
        }
    }

    if let Some(gpu) = gpu_worker {
        lines.push("\n**GPU Worker**".to_string());
        let mut status_line = format!("• Status: {}", gpu.health.display_stat());
        if let Some(name) = gpu.gpu.as_deref().filter(|s| !s.is_empty()) {
            let _ = write!(status_line, " · GPU: {}", shorten(name, 64));
        }
        lines.push(status_line);

        if gpu.version.is_some() || gpu.uptime_secs.is_some() || gpu.hot_pool.is_some() {
            let mut meta_parts = Vec::new();
            if let Some(ver) = gpu.version.as_deref().filter(|s| !s.is_empty()) {
                let commit = gpu
                    .commit
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|c| format!(" (`{c}`)"))
                    .unwrap_or_default();
                meta_parts.push(format!("v{ver}{commit}"));
            }
            if let Some(up) = gpu.uptime_secs {
                meta_parts.push(format!(
                    "up {}",
                    human_duration(chrono::TimeDelta::seconds(up as i64))
                ));
            }
            if let Some(hp) = &gpu.hot_pool_stats {
                meta_parts.push(format!(
                    "hot pool {}/{} idle (spawning {}, respawns {})",
                    hp.idle, hp.max_slots, hp.spawning, hp.respawns
                ));
            } else if let Some(hot) = gpu.hot_pool {
                meta_parts.push(format!("hot pool {}", if hot { "on" } else { "off" }));
            }
            if !meta_parts.is_empty() {
                lines.push(format!("• {}", meta_parts.join(" · ")));
            }
        }

        if !matches!(
            gpu.health,
            RemoteHealth::Offline | RemoteHealth::Unconfigured
        ) {
            let done = gpu.completed.max(gpu.renders);
            let mut counts = format!(
                "• Active: {} · Queued: {} · Done: {} · Failed: {} · Rejected: {}",
                gpu.active, gpu.queued, done, gpu.failed, gpu.rejected
            );
            if let Some(lat) = &gpu.latency_ms {
                let _ = write!(
                    counts,
                    " · p50/p95/max: {}/{}/{} ms",
                    lat.p50, lat.p95, lat.max
                );
            }
            lines.push(counts);
            if let Some(err) = gpu.last_error.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!(
                    "• Last worker error: `{}`",
                    shorten(&err.replace('\n', " "), 120)
                ));
            }
        }
    }

    if !d.spends.is_empty() {
        lines.push("\n**Monthly Spend**".to_string());
        for spend in &d.spends {
            let summary = spend_text(&spend.view).replace('\n', " · ");
            lines.push(format!("• **{}:** {summary}", display_name(spend.provider)));
        }
    }

    if !d.timers.is_empty() {
        let mut timers: Vec<&TimerState> = d.timers.iter().collect();
        // Put running and overdue timers first so anomalies jump out immediately.
        timers.sort_by_key(|t| match t.next {
            None => (0, 0),
            Some(next) if next <= d.now => (1, next.timestamp()),
            Some(next) => (2, next.timestamp()),
        });
        let timer_parts: Vec<String> = timers
            .into_iter()
            .take(8)
            .map(|t| {
                let state = match t.next {
                    None => "⏳ running".to_string(),
                    Some(next) if next <= d.now => {
                        format!("⚠️ overdue (<t:{}:R>)", next.timestamp())
                    }
                    Some(next) => format!("<t:{}:R>", next.timestamp()),
                };
                format!("**{}** {state}", t.name)
            })
            .collect();
        lines.push(format!("\n**Timers**\n{}", timer_parts.join(" · ")));
    }

    for panel in &d.panels {
        if !panel.rows.is_empty() {
            lines.push(format!("\n**{}**", panel.title));
            for row in panel.rows.iter().take(4) {
                lines.push(format!("• **{}:** {}", row.name, shorten(&row.value, 160)));
            }
        }
    }

    let feature_lines: Vec<String> = d
        .features
        .iter()
        .filter_map(|f| match &f.stats {
            Ok(stats) if !stats.is_empty() => {
                let parts: Vec<String> = stats
                    .iter()
                    .map(|s| format!("{}: {}", s.name, s.value))
                    .collect();
                Some(format!("• **{}:** {}", f.name, parts.join(" · ")))
            }
            Err(err) => Some(format!("• **{}:** ⚠️ {}", f.name, shorten(err, 80))),
            _ => None,
        })
        .collect();
    if !feature_lines.is_empty() {
        lines.push("\n**Feature Stats**".to_string());
        lines.extend(feature_lines);
    }

    if let Some((at, err)) = &d.errors.last {
        lines.push(format!(
            "\n**Last Error (<t:{}:R>):** `{}`",
            at.timestamp(),
            shorten(&err.replace('\n', " "), 200)
        ));
    }

    lines.push(format!("\n-# Snapshot taken <t:{}:R>", d.now.timestamp()));

    let mut row = vec![
        button(
            "control_panel:dash_refresh",
            "Refresh",
            ButtonStyle::Primary,
        )
        .emoji(emoji("🔄")),
        button(
            "control_panel:db_maintain",
            "Checkpoint & Optimize",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🧹")),
    ];
    if d.errors.last.is_some() {
        row.push(
            button(
                "control_panel:last_error",
                "Full Last Error",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🔍")),
        );
    }
    row.push(dashboard_back_button());

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(VIVY_TEAL),
            vec![
                v2_text(shorten(&lines.join("\n"), 3900)),
                v2_separator(),
                buttons(row),
            ],
        )])
}

/// Formats the ephemeral full last error response for the `[🔍 Full last error]` button.
pub(super) fn format_full_last_error(last: Option<&(DateTime<Utc>, String)>) -> Draft {
    let content = match last {
        Some((at, text)) => {
            let ts = at.timestamp();
            let header = format!("**Last error** — <t:{ts}:F> (<t:{ts}:R>)\n```\n");
            let footer = "\n```";
            let room = 2000usize.saturating_sub(header.chars().count() + footer.chars().count());
            let safe = text.replace("```", "`\u{200b}``");
            format!("{header}{}{footer}", shorten(&safe, room))
        }
        None => "No errors have been recorded since startup.".to_string(),
    };
    Draft::new()
        .content(content)
        .allowed_mentions(no_pings())
        .ephemeral()
}

pub async fn run(ctx: BotCtx, channel: ChannelId, interval_secs: u64, refresh: Arc<Notify>) {
    let mut message = match load_message_id(&ctx, channel).await {
        Ok(message) => message,
        Err(err) => {
            warn!("couldn't read the status message ID: {err:#}");
            None
        }
    };
    let mut tick = tokio::time::interval(Duration::from_secs(interval_secs));
    // After a slow update, wait for the next tick instead of catching up with a burst.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::task::spawn_blocking(svg::load_fonts);
    // The 15-minute slot of the last saved sample.
    let mut sampled = None;
    // The graphs' samples, read again only after new ones are saved: they don't change
    // in between.
    let mut history = Arc::new(History::new());
    let samples = ctx.timers.add("Status graphs", "every 15m");
    // Updates that failed in a row, and whether that run has been warned about yet. The
    // warning reaches the log channel; the failures before and after it only go to the
    // log at info level.
    let mut failures: u32 = 0;
    let mut warned = false;

    loop {
        // biased: check shutdown first, so a due tick can't win and skip the OFFLINE picture.
        let stopping = tokio::select! {
            biased;
            _ = ctx.shutdown.cancelled() => true,
            _ = tick.tick() => false,
            _ = refresh.notified() => {
                tick.reset();
                false
            }
        };
        let status = if stopping {
            offline(&ctx).await
        } else {
            let mut dashboard = gather(&ctx).await;
            let slot = dashboard.now.timestamp() / history::EVERY_SECS;
            if sampled != Some(slot) {
                sampled = Some(slot);
                samples.running();
                if let Err(err) = save_samples(&ctx, &dashboard).await {
                    warn!("couldn't save the status graphs' numbers: {err:#}");
                }
                history = Arc::new(load_history(&ctx, dashboard.now).await);
                // The first refresh in the next slot saves the next sample.
                let next = (slot + 1) * history::EVERY_SECS;
                samples.next_at(DateTime::from_timestamp(next, 0).unwrap_or(dashboard.now));
            }
            dashboard.history = Arc::clone(&history);
            online(dashboard).await
        };
        match show(&ctx, channel, message, status).await {
            Ok(id) => {
                failures = 0;
                warned = false;
                if Some(id) != message {
                    message = Some(id);
                    if let Err(err) = save_message_id(&ctx, channel, id).await {
                        warn!("couldn't save the status message ID: {err:#}");
                    }
                }
            }
            Err(err) => {
                failures += 1;
                // A reset connection or a Discord 5xx usually works on the next try, so
                // it only warns once it has lasted a few minutes.
                let network = is_network_error(&err);
                if warned || (network && failures < NETWORK_TRIES) {
                    info!("couldn't update the status message ({failures} in a row): {err:#}");
                } else {
                    warned = true;
                    let hint = if network {
                        format!("Discord couldn't be reached {failures} times in a row.")
                    } else {
                        "Is the bot in that channel?".to_string()
                    };
                    warn!(
                        "couldn't update the status message in <#{channel}> \
(features.control_panel.status_channel in config.toml): {err:#}. {hint} Further tries are \
logged at info level until one works."
                    );
                }
            }
        }
        if stopping {
            break;
        }
    }
}

/// Edits the existing message, or posts a new one if there is none (or it was deleted).
async fn show(
    ctx: &BotCtx,
    channel: ChannelId,
    existing: Option<MessageId>,
    status: Status,
) -> Result<MessageId> {
    // Replaces whatever the message had: the old picture, embed, or previous buttons.
    let mut draft = Draft::new()
        .content(status.content)
        .embeds(status.embed.into_iter().collect())
        .components(status.components)
        .remove_all_files();
    if let Some((name, png)) = status.picture {
        draft = draft.file(name, png);
    }
    if let Some(id) = existing {
        const UNKNOWN_MESSAGE: u64 = 10008;
        match draft.edit(&ctx.http, channel, id).await {
            Ok(_) => return Ok(id),
            Err(err) if error_code(&err) == Some(UNKNOWN_MESSAGE) => {} // deleted: post a new one
            Err(err) => return Err(err),
        }
    }
    let message = draft.send(&ctx.http, channel).await?;
    Ok(message.id)
}

/// The status picture. "Updated <t:…:R>" stays as text above it: Discord keeps counting
/// that up on its own, so a crashed bot is obvious even though it can't edit the message.
async fn online(dashboard: Dashboard) -> Status {
    let content = format!("-# Updated <t:{}:R>", dashboard.now.timestamp());
    let components = status_buttons(dashboard.errors.last.is_some());
    let dashboard = Arc::new(dashboard);
    let for_draw = Arc::clone(&dashboard);
    // Drawing takes some CPU and can read font files, so it runs on tokio's blocking threads.
    let drawn =
        tokio::task::spawn_blocking(move || svg::to_png(|| render::online_svg(&for_draw))).await;
    match drawn {
        Ok(Ok(png)) => Status {
            content,
            picture: Some(("status.png".to_string(), png)),
            embed: None,
            components,
        },
        Ok(Err(err)) => {
            warn!("couldn't draw the status picture, showing the embed: {err:#}");
            Status {
                content,
                picture: None,
                embed: Some(online_embed(&dashboard)),
                components,
            }
        }
        Err(err) => {
            warn!("drawing the status picture failed, showing the embed: {err}");
            Status {
                content,
                picture: None,
                embed: Some(online_embed(&dashboard)),
                components,
            }
        }
    }
}

async fn offline(ctx: &BotCtx) -> Status {
    let now = Utc::now();
    let (name, uptime) = (bot_name(ctx), now - ctx.started_at);
    let content = format!("-# Stopped <t:{}:f>", now.timestamp());
    let drawn = tokio::task::spawn_blocking(move || {
        svg::to_png(|| render::offline_svg(&name, &version(), now, uptime))
    })
    .await;
    match drawn {
        Ok(Ok(png)) => Status {
            content,
            picture: Some(("status.png".to_string(), png)),
            embed: None,
            components: Vec::new(),
        },
        _ => Status {
            content,
            picture: None,
            embed: Some(offline_embed(ctx)),
            components: Vec::new(),
        },
    }
}

/// Everything the status shows, read now.
async fn gather(ctx: &BotCtx) -> Dashboard {
    let now = Utc::now();
    let latency = ctx.gateway.latencies().into_iter().flatten().max();
    let enabled: Vec<_> = ctx
        .features
        .iter()
        .filter(|feature| ctx.gate(feature.name()).enabled)
        .cloned()
        .collect();
    let (memory_bytes, db_bytes, spends, results) = tokio::join!(
        memory_used(),
        database_size(ctx),
        spend_views(ctx),
        futures::future::join_all(enabled.iter().map(|feature| async move {
            let (stats, panels) = tokio::join!(feature.stats(ctx), feature.panels(ctx));
            (feature.name(), stats, panels)
        })),
    );
    let mut features = Vec::new();
    let mut panels: Vec<Panel> = Vec::new();
    for (name, stats, panel_res) in results {
        features.push(FeatureView {
            name,
            stats: stats.map_err(|err| format!("{err:#}")),
        });
        match panel_res {
            Ok(new) => merge_panels(&mut panels, new),
            Err(err) => warn!("couldn't load {name}'s status box: {err:#}"),
        }
    }
    Dashboard {
        now,
        bot_name: bot_name(ctx),
        version: version(),
        uptime: now - ctx.started_at,
        servers: ctx.guild_ids().len(),
        latency_ms: latency.map(|l| l.as_secs_f64() * 1000.0),
        memory_mb: memory_bytes.map(megabytes),
        database_mb: megabytes(db_bytes),
        errors: error_stats(),
        ai: ai_view(ctx),
        spends,
        features,
        panels,
        timers: ctx.timers.list(),
        // Filled in by `run`, which keeps the samples between refreshes.
        history: Arc::new(History::new()),
    }
}

/// The samples the graphs draw: a week of everything, and this month of spend.
async fn load_history(ctx: &BotCtx, now: DateTime<Utc>) -> History {
    let (at, month_start) = (now.timestamp(), render::month_bounds(now).0.timestamp());
    ctx.db
        .read(move |conn| Ok(history::load_for_graphs(conn, at, month_start)?))
        .await
        .unwrap_or_else(|err| {
            warn!("couldn't read the status graphs' numbers: {err:#}");
            History::new()
        })
}

/// Adds `new` to `panels`: rows of a panel whose title is already there go into that one,
/// and so does its picture if that one has none.
fn merge_panels(panels: &mut Vec<Panel>, new: Vec<Panel>) {
    for panel in new {
        match panels.iter_mut().find(|p| p.title == panel.title) {
            Some(existing) => {
                existing.rows.extend(panel.rows);
                if existing.picture.is_none() {
                    existing.picture = panel.picture;
                }
            }
            None => panels.push(panel),
        }
    }
}

/// Saves this minute's numbers for the graphs: the system's, each provider's spend, and every
/// feature stat that is a plain finite number.
async fn save_samples(ctx: &BotCtx, d: &Dashboard) -> Result<()> {
    let mut values = Vec::new();
    let mut push = |key: String, value: f64| {
        if value.is_finite() {
            values.push((key, value));
        }
    };
    push(history::DATABASE.to_string(), d.database_mb);
    if let Some(v) = d.latency_ms {
        push(history::LATENCY.to_string(), v);
    }
    if let Some(v) = d.memory_mb {
        push(history::MEMORY.to_string(), v);
    }
    for spend in &d.spends {
        if let Ok(view) = &spend.view {
            push(history::spend_key(spend.provider), view.usd);
        }
    }
    for feature in &d.features {
        for stat in feature.stats.iter().flatten() {
            if let Ok(number) = stat.value.parse::<f64>() {
                push(history::stat_key(feature.name, &stat.name), number);
            }
        }
    }
    // Every sample of a slot gets the slot's start time, so they line up.
    let at = d.now.timestamp() / history::EVERY_SECS * history::EVERY_SECS;
    ctx.db
        .call(move |conn| Ok(history::record(conn, at, &values)?))
        .await
}

fn bot_name(ctx: &BotCtx) -> String {
    ctx.bot_name.clone()
}

/// "0.1.0 · abc1234"
fn version() -> String {
    format!("{VERSION} · {GIT_COMMIT}")
}

/// The provider and model chat uses now, and whether it fell back from the main one.
fn ai_view(ctx: &BotCtx) -> Option<AiView> {
    let chat = ctx.ai.chat()?;
    Some(AiView {
        provider: display_name(chat.name()).to_string(),
        model: chat.model().to_string(),
        fallback: ctx.ai.switched().map(|(main, switched)| {
            format!(
                "{} {}; trying again <t:{}:R>",
                display_name(main),
                switched.outage.describe(),
                switched.retry_at.timestamp()
            )
        }),
    })
}

/// What each provider that's set up cost this month.
async fn spend_views(ctx: &BotCtx) -> Vec<ProviderSpend> {
    let mut views = Vec::new();
    for spend in &ctx.ai.spends {
        views.push(ProviderSpend {
            provider: spend.provider(),
            view: spend_view(ctx, spend).await,
        });
    }
    views
}

/// What one provider cost this month: the company's bill (with an Admin API key) or the
/// estimate, and, when turned on under `[ai.claude]` / `[ai.openai]`, the cache hit rate
/// and the cost per job.
async fn spend_view(ctx: &BotCtx, spend: &Spend) -> std::result::Result<SpendView, String> {
    let (show_cache_hits, show_job_costs) = match spend.provider() {
        "claude" => {
            let config = &ctx.config.ai.claude;
            (config.show_cache_hits, config.show_job_costs)
        }
        "gemini" => {
            let config = &ctx.config.ai.gemini;
            (config.show_cache_hits, config.show_job_costs)
        }
        _ => {
            let config = &ctx.config.ai.openai;
            (config.show_cache_hits, config.show_job_costs)
        }
    };
    let month = spend.this_month().await.map_err(|err| format!("{err:#}"))?;
    let admin_key = spend.admin_key();
    let billed = admin_key == AdminKey::Working;
    let admin_key_failing = matches!(admin_key, AdminKey::Failing(_));
    let admin_key = match admin_key {
        AdminKey::Off => "Admin key: off".to_string(),
        AdminKey::Unused => "Admin key: set, but billed_spend is off".to_string(),
        AdminKey::Starting => "Admin key: on, reading the bill".to_string(),
        AdminKey::Working => "Admin key: on".to_string(),
        AdminKey::Failing(why) => format!("Admin key: failing ({})", shorten(&why, 120)),
    };
    Ok(SpendView {
        usd: month.usd,
        budget: spend.budget(),
        billed,
        admin_key,
        admin_key_failing,
        last_read: spend.last_read().map(|read| {
            format!(
                "Last read <t:{}:R>: ${:.2} billed",
                read.at.timestamp(),
                read.usd
            )
        }),
        cache_hits: month.cache_hits.filter(|_| show_cache_hits),
        warm_cache: warm_cache(ctx, spend).await,
        jobs: show_job_costs.then_some(month.jobs),
    })
}

/// What the chat cache keep-warm pings saved this month, net, once they've run (see
/// `ai/claude/keep_warm.rs`).
async fn warm_cache(ctx: &BotCtx, spend: &Spend) -> Option<f64> {
    let config = &ctx.config.ai.claude;
    if spend.provider() != "claude" || !config.show_cache_hits {
        return None;
    }
    match ai::claude::keep_warm::this_month(&ctx.db, Utc::now()).await {
        Ok(month) if month.pings > 0 => Some(month.net_usd()),
        Ok(_) => None,
        Err(err) => {
            warn!("couldn't read the keep-warm numbers: {err:#}");
            None
        }
    }
}

/// Discord embed limits enforced on the fallback embed.
const MAX_EMBED_FIELDS: usize = 25;
const MAX_FIELD_NAME_CHARS: usize = 256;
const MAX_FIELD_VALUE_CHARS: usize = 1000;
const MAX_EMBED_TOTAL_CHARS: usize = 6000;

/// The same as the picture, as an embed: shown when the picture can't be drawn.
fn online_embed(d: &Dashboard) -> Embed {
    let errors = &d.errors;
    let title = "🟢 Online";
    let mut fields = Vec::new();
    let mut total_chars = title.chars().count();

    let mut push_field = |name: &str, value: String, inline: bool| {
        if fields.len() >= MAX_EMBED_FIELDS {
            return;
        }
        let name = shorten(name.trim(), MAX_FIELD_NAME_CHARS);
        if name.is_empty() || value.trim().is_empty() {
            return;
        }
        let name_len = name.chars().count();
        let remaining = MAX_EMBED_TOTAL_CHARS.saturating_sub(total_chars);
        if remaining <= name_len {
            return;
        }
        let max_val = MAX_FIELD_VALUE_CHARS.min(remaining - name_len);
        let value = shorten(&value, max_val);
        if value.trim().is_empty() {
            return;
        }
        total_chars += name_len + value.chars().count();
        fields.push(field(name, value, inline));
    };

    push_field("Uptime", human_duration(d.uptime), true);
    push_field("Version", format!("{VERSION} (`{GIT_COMMIT}`)"), true);
    push_field(
        "Latency",
        d.latency_ms
            .filter(|ms| ms.is_finite())
            .map_or("–".to_string(), |ms| format!("{ms:.0} ms")),
        true,
    );
    push_field("Servers", d.servers.to_string(), true);
    push_field(
        "Memory",
        d.memory_mb
            .filter(|mb| mb.is_finite())
            .map_or("–".to_string(), |mb| format!("{mb:.1} MB")),
        true,
    );
    push_field("Database", format!("{:.1} MB", d.database_mb), true);
    push_field("AI", ai_text(d.ai.as_ref()), true);
    push_field(
        "Errors",
        format!(
            "{} in the last hour\n{} today",
            errors.last_hour, errors.last_day
        ),
        true,
    );
    for spend in &d.spends {
        let title = format!("{} spend", display_name(spend.provider));
        push_field(&title, spend_text(&spend.view), true);
    }
    if let Some((at, text)) = &errors.last {
        push_field(
            "Last error",
            format!("<t:{}:R>\n{}", at.timestamp(), shorten(text, 900)),
            false,
        );
    }

    for panel in &d.panels {
        if panel.rows.is_empty() {
            continue;
        }
        let text = panel
            .rows
            .iter()
            .map(|row| format!("**{}:** {}", row.name, row.value))
            .collect::<Vec<_>>()
            .join("\n");
        push_field(panel.title.as_str(), text, false);
    }

    if !d.timers.is_empty() {
        let text = d
            .timers
            .iter()
            .map(|timer| {
                let next = match timer.next {
                    Some(at) => format!("next <t:{}:R>", at.timestamp()),
                    None => "running".to_string(),
                };
                let last = match timer.last {
                    Some(at) => format!(", ran <t:{}:R>", at.timestamp()),
                    None => String::new(),
                };
                format!("**{}** ({}): {next}{last}", timer.name, timer.every)
            })
            .collect::<Vec<_>>()
            .join("\n");
        push_field("Timers", text, false);
    }

    // One block per feature, from its `stats()`.
    for feature in &d.features {
        let value = match &feature.stats {
            Ok(stats) if stats.is_empty() => continue,
            Ok(stats) => stats
                .iter()
                .map(|stat| format!("{}: {}", stat.name, stat.value))
                .collect::<Vec<_>>()
                .join("\n"),
            Err(err) => format!("couldn't load stats: {err}"),
        };
        push_field(feature.name, value, true);
    }
    let mut embed = EmbedBuilder::new().title(title).color(GREEN);
    for f in fields {
        embed = embed.field(f);
    }
    embed.build()
}

fn offline_embed(ctx: &BotCtx) -> Embed {
    let now = Utc::now();
    EmbedBuilder::new()
        .title("🔴 Offline")
        .color(RED)
        .field(field("Stopped", format!("<t:{}:f>", now.timestamp()), true))
        .field(field(
            "Was up for",
            human_duration(now - ctx.started_at),
            true,
        ))
        .field(field(
            "Version",
            format!("{VERSION} (`{GIT_COMMIT}`)"),
            true,
        ))
        .build()
}

fn ai_text(ai: Option<&AiView>) -> String {
    let Some(ai) = ai else {
        return "Off (no key)".to_string();
    };
    let mut lines = vec![ai.provider.clone(), format!("`{}`", ai.model)];
    lines.extend(ai.fallback.clone());
    lines.join("\n")
}

fn spend_text(spend: &std::result::Result<SpendView, String>) -> String {
    let spend = match spend {
        Ok(spend) => spend,
        Err(err) => return format!("couldn't read it: {err}"),
    };
    let budget = match spend.budget {
        budget if budget > 0.0 => format!(" of ${budget:.0}"),
        _ => String::new(),
    };
    let source = if spend.billed { "billed" } else { "estimate" };
    let mut lines = vec![
        format!("${:.2}{budget} this month ({source})", spend.usd),
        spend.admin_key.clone(),
    ];
    lines.extend(spend.last_read.clone());
    if let Some(hits) = spend.cache_hits {
        lines.push(format!("Cache hits: {:.0}% of input", hits * 100.0));
    }
    if let Some(net) = spend.warm_cache {
        lines.push(render::warm_cache_text(net));
    }
    for (job, usd) in spend.jobs.iter().flatten() {
        lines.push(format!("{job}: ${usd:.2}"));
    }
    lines.join("\n")
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// Memory used by this process, refreshed on a blocking thread via the persistent `SYS`
/// handle so only this process's memory is probed.
async fn memory_used() -> Option<u64> {
    tokio::task::spawn_blocking(|| {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, get_current_pid};
        let pid = get_current_pid().ok()?;
        let mut system = SYS.lock().unwrap_or_else(|e| e.into_inner());
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_memory(),
        );
        Some(system.process(pid)?.memory())
    })
    .await
    .ok()
    .flatten()
}

/// The database file plus its write-ahead log.
async fn database_size(ctx: &BotCtx) -> u64 {
    let path = &ctx.config.database;
    let wal = format!("{path}-wal");
    let (main, wal) = tokio::join!(tokio::fs::metadata(path), tokio::fs::metadata(&wal));
    main.map_or(0, |m| m.len()) + wal.map_or(0, |m| m.len())
}

/// The saved status message, if it's in the configured channel.
async fn load_message_id(ctx: &BotCtx, channel: ChannelId) -> Result<Option<MessageId>> {
    let saved: Option<String> = ctx
        .db
        .read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM control_panel_state WHERE key = 'status_message'",
                    [],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?;
    Ok(saved.and_then(|value| parse_location(&value, channel)))
}

async fn save_message_id(ctx: &BotCtx, channel: ChannelId, message: MessageId) -> Result<()> {
    let value = format!("{channel}/{message}");
    ctx.db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO control_panel_state (key, value) VALUES ('status_message', ?1)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [value],
            )?;
            Ok(())
        })
        .await
}

/// Reads "channel/message", ignoring it when the channel was changed in the config.
fn parse_location(value: &str, channel: ChannelId) -> Option<MessageId> {
    let (saved_channel, message) = value.split_once('/')?;
    if saved_channel != channel.to_string() {
        return None;
    }
    MessageId::new_checked(message.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Stat;

    #[test]
    fn panels_with_one_title_merge() {
        let panel = |title: &str, row: &str| Panel {
            title: title.into(),
            rows: vec![Stat::new(row, 1)],
            picture: (row == "Mood").then(|| "face".to_string()),
        };
        let mut panels = Vec::new();
        merge_panels(&mut panels, vec![panel("Vivy's mind", "Next check-in")]);
        merge_panels(
            &mut panels,
            vec![panel("Other", "a"), panel("Vivy's mind", "Mood")],
        );
        assert_eq!(panels.len(), 2);
        let names: Vec<&str> = panels[0].rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Next check-in", "Mood"]);
        assert_eq!(panels[0].picture.as_deref(), Some("face"));
    }

    #[test]
    fn saved_location() {
        let channel = ChannelId::new(5);
        assert_eq!(parse_location("5/9", channel), Some(MessageId::new(9)));
        assert_eq!(parse_location("5/0", channel), None);
        assert_eq!(parse_location("6/9", channel), None);
        assert_eq!(parse_location("junk", channel), None);
    }

    #[test]
    fn online_embed_caps_fields_lengths_and_skips_empty_panels() {
        use crate::core::logging::ErrorStats;
        use chrono::TimeDelta;

        let now = Utc::now();
        let big_features: Vec<FeatureView> = (0..30)
            .map(|_| FeatureView {
                name: "feature",
                stats: Ok(vec![Stat::new("info", "x".repeat(1200))]),
            })
            .collect();
        let dashboard = Dashboard {
            now,
            bot_name: "Vivy".into(),
            version: "0.1.0".into(),
            uptime: TimeDelta::hours(1),
            servers: 1,
            latency_ms: Some(f64::NAN),
            memory_mb: Some(f64::INFINITY),
            database_mb: 1.0,
            errors: ErrorStats {
                last_hour: 0,
                last_day: 0,
                per_hour: [0; 24],
                last: None,
            },
            ai: None,
            spends: Vec::new(),
            features: big_features,
            panels: vec![Panel {
                title: "Empty panel".into(),
                rows: Vec::new(),
                picture: None,
            }],
            timers: Vec::new(),
            history: Arc::new(History::new()),
        };
        let embed = online_embed(&dashboard);
        assert!(embed.fields.len() <= MAX_EMBED_FIELDS);
        assert!(
            embed.fields.iter().all(|f| f.name != "Empty panel"),
            "empty panel should be skipped"
        );
        let mut total = embed.title.as_deref().map_or(0, |t| t.chars().count());
        for f in &embed.fields {
            assert!(f.value.chars().count() <= MAX_FIELD_VALUE_CHARS);
            total += f.name.chars().count() + f.value.chars().count();
        }
        assert!(
            total <= MAX_EMBED_TOTAL_CHARS,
            "total chars {total} exceeded {MAX_EMBED_TOTAL_CHARS}"
        );
    }

    #[test]
    fn status_buttons_and_full_last_error_draft() {
        let without_err = status_buttons(false);
        let json0 = serde_json::to_value(&without_err).unwrap();
        let labels0: Vec<&str> = json0[0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels0, ["Refresh"]);
        assert_eq!(json0[0]["components"][0]["emoji"]["name"], "🔄");

        let with_err = status_buttons(true);
        let json1 = serde_json::to_value(&with_err).unwrap();
        let labels1: Vec<&str> = json1[0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels1, ["Refresh", "Full last error"]);
        assert_eq!(json1[0]["components"][1]["emoji"]["name"], "🔍");

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let err_draft = format_full_last_error(Some(&(now, "full error ```trace```".into())));
        let text = err_draft.content.as_deref().unwrap();
        assert!(text.contains("<t:1800000000:F>"));
        assert!(text.contains("full error"));
        assert!(text.chars().count() <= 2000);

        let empty_draft = format_full_last_error(None);
        assert!(
            empty_draft
                .content
                .as_deref()
                .unwrap()
                .contains("No errors")
        );
    }

    #[test]
    fn owner_status_v2_renders_db_health_notice_and_maintain_button() {
        use crate::core::db::{DbLatencySummary, TableFootprint};
        use crate::core::logging::ErrorStats;
        use chrono::TimeDelta;

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let dashboard = Dashboard {
            now,
            bot_name: "Vivy".into(),
            version: "0.2.0 · abc1234".into(),
            uptime: TimeDelta::hours(2),
            servers: 3,
            latency_ms: Some(42.0),
            memory_mb: Some(128.5),
            database_mb: 12.0,
            errors: ErrorStats {
                last_hour: 0,
                last_day: 1,
                per_hour: [0; 24],
                last: None,
            },
            ai: None,
            spends: Vec::new(),
            features: Vec::new(),
            panels: Vec::new(),
            timers: Vec::new(),
            history: Arc::new(History::new()),
        };
        let health = DbHealth {
            main_bytes: 10 * 1_048_576,
            wal_bytes: 2 * 1_048_576,
            page_size: 16_384,
            page_count: 640,
            freelist_count: 32,
            freelist_bytes: 32 * 16_384,
            auto_vacuum: 2,
            journal_mode: "wal".to_string(),
            latency: DbLatencySummary {
                reads: 120,
                writes: 45,
                slow_queries: 1,
                p50_us: 1_500,
                p95_us: 8_200,
                max_us: 105_000,
                sample_count: 165,
            },
            top_tables: vec![
                TableFootprint {
                    name: "snail_pictures".to_string(),
                    bytes: 6 * 1_048_576,
                },
                TableFootprint {
                    name: "chat_turns".to_string(),
                    bytes: 3 * 1_048_576,
                },
            ],
        };
        let notice = "Report: checkpointed 12 pages, vacuumed=true, optimized=true";
        let draft = build_owner_status_v2(&dashboard, Some(&health), None, Some(notice));

        let json = serde_json::to_value(&draft).unwrap();
        let children = json["components"][0]["components"].as_array().unwrap();
        let text = children[0]["content"].as_str().unwrap();
        assert!(text.chars().count() <= 4000);
        assert!(text.contains(notice));
        assert!(text.contains("**Database Health**"));
        assert!(text.contains("DB: 10.0 MB · WAL: 2.0 MB"));
        assert!(text.contains("Free: 0.5 MB (5.0%) · auto_vacuum=INCREMENTAL"));
        assert!(text.contains("Reads: 120 · Writes: 45 · p50/p95/max: 1.5/8.2/105.0 ms · slow: 1"));
        assert!(text.contains("`snail_pictures` (6.0 MB)"));
        assert!(text.contains("`chat_turns` (3.0 MB)"));

        let btns = children[2]["components"].as_array().unwrap();
        assert!(btns.len() <= 5);
        assert_eq!(btns[0]["custom_id"], "control_panel:dash_refresh");
        assert_eq!(btns[1]["custom_id"], "control_panel:db_maintain");
        assert_eq!(btns[1]["label"], "Checkpoint & Optimize");
        assert_eq!(btns[1]["emoji"]["name"], "🧹");
        assert_eq!(btns[2]["custom_id"], "dashboard:home");

        let without_health = build_owner_status_v2(&dashboard, None, None, None);
        let j2 = serde_json::to_value(&without_health).unwrap();
        let t2 = j2["components"][0]["components"][0]["content"]
            .as_str()
            .unwrap();
        assert!(!t2.contains("**Database Health**"));
        assert!(!t2.contains("**GPU Worker**"));
    }

    #[test]
    fn owner_status_v2_renders_gpu_worker_section_below_db_health_within_v2_limits() {
        use crate::core::db::{DbLatencySummary, TableFootprint};
        use crate::core::logging::ErrorStats;
        use crate::util::mujoco::{RemoteHotPoolStats, RemoteLatencyStats};
        use chrono::TimeDelta;

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let dashboard = Dashboard {
            now,
            bot_name: "Vivy".into(),
            version: "0.3.0 · abc1234".into(),
            uptime: TimeDelta::hours(4),
            servers: 5,
            latency_ms: Some(38.0),
            memory_mb: Some(140.0),
            database_mb: 14.0,
            errors: ErrorStats {
                last_hour: 0,
                last_day: 0,
                per_hour: [0; 24],
                last: None,
            },
            ai: None,
            spends: Vec::new(),
            features: Vec::new(),
            panels: Vec::new(),
            timers: Vec::new(),
            history: Arc::new(History::new()),
        };
        let db_health = DbHealth {
            main_bytes: 12 * 1_048_576,
            wal_bytes: 2 * 1_048_576,
            page_size: 16_384,
            page_count: 768,
            freelist_count: 16,
            freelist_bytes: 16 * 16_384,
            auto_vacuum: 2,
            journal_mode: "wal".to_string(),
            latency: DbLatencySummary {
                reads: 200,
                writes: 50,
                slow_queries: 0,
                p50_us: 1_000,
                p95_us: 4_000,
                max_us: 12_000,
                sample_count: 250,
            },
            top_tables: vec![TableFootprint {
                name: "chat_turns".to_string(),
                bytes: 5 * 1_048_576,
            }],
        };
        let gpu = RemoteWorkerStats {
            health: RemoteHealth::Ready {
                renderer: Some("filament".into()),
                encoder: Some("h264_nvenc".into()),
                active: 1,
                renders: 42,
            },
            version: Some("0.2.0".into()),
            commit: Some("abc1234".into()),
            uptime_secs: Some(3665),
            gpu: Some("NVIDIA GeForce RTX 4080".into()),
            active: 1,
            queued: 1,
            renders: 42,
            completed: 42,
            failed: 2,
            timed_out: 1,
            rejected: 3,
            hot_pool: Some(true),
            draining: false,
            latency_ms: Some(RemoteLatencyStats {
                p50: 850,
                p95: 1420,
                max: 2100,
            }),
            last_error: None,
            recent_jobs: Vec::new(),
            hot_pool_stats: Some(RemoteHotPoolStats {
                idle: 1,
                busy: 1,
                spawning: 0,
                max_slots: 2,
                respawns: 1,
            }),
        };

        let draft = build_owner_status_v2(&dashboard, Some(&db_health), Some(&gpu), None);
        let json = serde_json::to_value(&draft).unwrap();
        let children = json["components"][0]["components"].as_array().unwrap();
        let text = children[0]["content"].as_str().unwrap();
        assert!(text.chars().count() <= 3900);

        let db_pos = text.find("**Database Health**").unwrap();
        let gpu_pos = text.find("**GPU Worker**").unwrap();
        assert!(
            gpu_pos > db_pos,
            "GPU Worker must appear below Database Health"
        );
        assert!(text.contains("ready (filament · h264_nvenc, 1 active)"));
        assert!(text.contains("NVIDIA GeForce RTX 4080"));
        assert!(text.contains("v0.2.0 (`abc1234`)"));
        assert!(text.contains("Active: 1 · Queued: 1 · Done: 42 · Failed: 2 · Rejected: 3"));
        assert!(text.contains("p50/p95/max: 850/1420/2100 ms"));

        // Verify button emojis are valid Discord emojis (no bare text-presentation symbols).
        let btns = children[2]["components"].as_array().unwrap();
        assert_eq!(btns[0]["emoji"]["name"], "🔄");
        assert_eq!(btns[1]["emoji"]["name"], "🧹");
    }

    #[tokio::test]
    async fn memory_used_reads_current_process_via_persistent_sys() {
        let bytes = memory_used().await;
        assert!(bytes.is_some_and(|b| b > 0));
    }
}
