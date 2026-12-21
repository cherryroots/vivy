//! Snails history backfill (managed via the admin-only `🐌 Snails Backfill` tab in `/dashboard`).
//!
//! Nothing starts on its own: an admin clicks Start in `/dashboard`. The crawl goes channel by
//! channel, 100 messages at a time from the newest back, and saves its place after every page,
//! so pausing, restarting the bot or a network failure never loses work. A crawl an admin
//! started (and didn't pause) carries on when the bot restarts.
//!
//! On every start, channels the backfill has read before are caught up: what was posted
//! there while the bot was offline is read (from the newest message read or saved, forward)
//! and checked like new messages. That's not a backfill start; channels never crawled stay
//! untouched until an admin starts one.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use chrono::Utc;
use futures::stream::{self, StreamExt};
use tracing::{debug, info, warn};
use twilight_model::channel::message::component::ButtonStyle;

use super::index;
use super::store::{self, CrawlStatus, HostFailures};
use super::{check, collect};
use crate::core::{BotCtx, ComponentInteraction, Respond as _, Result, user_error};
use crate::util::count;
use crate::util::discord::{
    Channel, ChannelId, ChannelType, Draft, GuildId, MessageId, Page, VIVY_TEAL, button, buttons,
    dashboard_back_button, emoji, error_status, get_messages, no_pings, v2_container, v2_separator,
    v2_text,
};
use crate::util::shorten;

/// Messages indexed at the same time. Each downloads its pictures from Discord's media proxy.
const PARALLEL: usize = 8;
/// Discord's largest page of messages.
const PAGE: u16 = 100;
/// Wait after a failed page before trying again.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Servers with a crawl running in this process, so a second start doesn't run two.
static WORKERS: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Default::default);

/// RAII guard for [`WORKERS`] membership so a panic, cancellation, or error never leaks a
/// guild lock and blocks future backfills until restart.
struct WorkerGuard {
    guild: u64,
    held: bool,
}

impl WorkerGuard {
    fn acquire(guild: u64) -> Option<Self> {
        let inserted = WORKERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(guild);
        inserted.then(|| Self { guild, held: true })
    }

    fn release(&mut self) {
        if self.held {
            WORKERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.guild);
            self.held = false;
        }
    }

    fn try_reacquire(&mut self) -> bool {
        if self.held {
            return true;
        }
        if WORKERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.guild)
        {
            self.held = true;
            true
        } else {
            false
        }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Short one-line backfill status for the admin-only `/dashboard` overview.
pub async fn dashboard_summary(ctx: &BotCtx, guild: GuildId) -> Result<String> {
    let g = guild.get();
    let status = ctx
        .db
        .read(move |conn| Ok(store::crawl_status(conn, g)?))
        .await?;
    Ok(if status.channels == 0 {
        "Not started".to_string()
    } else if status.running {
        format!("Running · {}/{} channels", status.finished, status.channels)
    } else if status.finished == status.channels {
        format!("Done · {}/{} channels", status.finished, status.channels)
    } else {
        format!("Paused · {}/{} channels", status.finished, status.channels)
    })
}

/// Renders the ephemeral Components V2 Backfill panel for `/dashboard`.
pub async fn render_dashboard(ctx: &BotCtx, guild: GuildId, notice: Option<&str>) -> Result<Draft> {
    let g = guild.get();
    let (status, unfinished, failed_channels, failures, dropped) = ctx
        .db
        .read(move |conn| {
            Ok((
                store::crawl_status(conn, g)?,
                store::unfinished_crawl_channels(conn, g)?,
                store::failed_crawl_channels(conn, g)?,
                store::failures_by_host(conn, g)?,
                store::dropped_by_host(conn, g)?,
            ))
        })
        .await?;
    let mut next = None;
    for &(ch, before) in &unfinished {
        if ctx
            .allows_async("snails", Some(guild), ChannelId::new(ch))
            .await
        {
            next = Some((ch, before));
            break;
        }
    }
    Ok(build_backfill_v2_draft(
        &status,
        next.map(|(ch, _)| ch),
        &failed_channels,
        &failures,
        &dropped,
        notice,
    ))
}

fn build_backfill_v2_draft(
    status: &CrawlStatus,
    current_channel: Option<u64>,
    failed_channels: &[(u64, String)],
    failures: &[HostFailures],
    dropped: &[(String, u64)],
    notice: Option<&str>,
) -> Draft {
    let mut text = String::from("## 🐌 Snails Backfill & Admin\n");
    if let Some(n) = notice {
        text.push_str(n);
        text.push_str("\n\n");
    }
    text.push_str(&describe(status));
    if let (true, Some(channel)) = (status.running, current_channel) {
        text.push_str(&format!("\nReading <#{channel}> now."));
    }
    text.push_str(&describe_failed_channels(failed_channels));
    text.push_str(&describe_failures(failures));
    text.push_str(&describe_dropped(dropped));

    let toggle = if status.running {
        button("snails:bf:pause", "Pause Backfill", ButtonStyle::Danger).emoji(emoji("⏸️"))
    } else if status.channels == 0 {
        button("snails:bf:start", "Start Backfill", ButtonStyle::Success).emoji(emoji("▶️"))
    } else if status.finished == status.channels {
        button(
            "snails:bf:start",
            "Check New Channels",
            ButtonStyle::Success,
        )
        .emoji(emoji("🔍"))
    } else {
        button("snails:bf:start", "Resume Backfill", ButtonStyle::Success).emoji(emoji("▶️"))
    };
    let mut btns = vec![
        toggle,
        button("snails:bf:refresh", "Refresh", ButtonStyle::Secondary).emoji(emoji("🔄")),
    ];
    if !failures.is_empty() || !dropped.is_empty() || !failed_channels.is_empty() {
        btns.push(
            button("snails:bf:retry", "Retry Dropped", ButtonStyle::Secondary).emoji(emoji("🔁")),
        );
    }
    btns.push(
        button(
            "snails:bf:reset_ask",
            "Reset Leaderboard",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🗑️")),
    );
    btns.push(dashboard_back_button());
    let row = buttons(btns);

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(VIVY_TEAL),
            vec![v2_text(shorten(&text, 3900)), v2_separator(), row],
        )])
}

/// Handles `snails:bf:<start|pause|refresh|retry|reset_ask|reset_ok>` buttons inside `/dashboard`.
pub async fn handle_component(ctx: &BotCtx, i: &ComponentInteraction, action: &str) -> Result<()> {
    if !(ctx.is_admin(i.user.id) || ctx.is_owner(i.user.id)) {
        return Err(user_error("Only admins can manage snails backfill."));
    }
    let Some(guild) = i.guild_id else {
        return Err(user_error("Snails backfill is only available in servers."));
    };
    let g = guild.get();
    i.defer(ctx).await?;
    if action == "reset_ask" {
        let confirm = Draft::new()
            .v2()
            .ephemeral()
            .allowed_mentions(no_pings())
            .components(vec![v2_container(
                Some(0xED4245),
                vec![
                    v2_text(
                        "### ⚠️ Reset Snail Leaderboard?\n\
                         Everyone's snail counts in this server will start from zero. Saved links and pictures stay, so reposts of older posts still count.",
                    ),
                    v2_separator(),
                    buttons([
                        button(
                            "snails:bf:reset_ok",
                            "Confirm Reset",
                            ButtonStyle::Danger,
                        )
                        .emoji(emoji("🗑️")),
                        button("snails:bf:refresh", "Cancel", ButtonStyle::Secondary),
                    ]),
                ],
            )]);
        i.edit_response(ctx, confirm).await?;
        return Ok(());
    }
    let notice = match action {
        "start" => {
            let channels = list_channels(ctx, guild).await?;
            let total = channels.len();
            let added = ctx
                .db
                .call(move |conn| {
                    let tx = conn.transaction()?;
                    let added = store::add_crawl_channels(&tx, g, &channels)?;
                    store::set_running(&tx, g, true)?;
                    tx.commit()?;
                    Ok(added)
                })
                .await?;
            info!(guild = g, channels = total, added, "snail backfill started");
            spawn_worker(ctx, guild);
            Some(format!(
                "▶️ Started backfill across {total} channels & threads ({added} new). Keeps running after restarts."
            ))
        }
        "pause" => {
            ctx.db
                .call(move |conn| Ok(store::set_running(conn, g, false)?))
                .await?;
            info!(guild = g, "snail backfill paused");
            Some(
                "⏸️ Paused after the current page. Press **Resume Backfill** to continue later."
                    .to_string(),
            )
        }
        "retry" => {
            let now = Utc::now().timestamp();
            let (requeued_channels, requeued_pics, cleared_dropped) = ctx
                .db
                .call(move |conn| {
                    let tx = conn.transaction()?;
                    let ch = store::retry_failed_crawl_channels(&tx, g)?;
                    let pics = store::retry_waiting_now(&tx, g, now)?;
                    let dropped = store::clear_dropped(&tx, g)?;
                    if ch > 0 {
                        store::set_running(&tx, g, true)?;
                    }
                    tx.commit()?;
                    Ok((ch, pics, dropped))
                })
                .await?;
            if requeued_channels > 0 {
                spawn_worker(ctx, guild);
            }
            info!(
                guild = g,
                requeued_channels, requeued_pics, cleared_dropped, "snail backfill retry requested"
            );
            let mut parts = Vec::new();
            if requeued_channels > 0 {
                parts.push(format!(
                    "re-queued {} unreadable channel(s)",
                    requeued_channels
                ));
            }
            if requeued_pics > 0 {
                parts.push(format!(
                    "scheduled {} picture(s) for immediate retry",
                    requeued_pics
                ));
            }
            if cleared_dropped > 0 {
                parts.push(format!(
                    "cleared {} dropped host counter(s)",
                    cleared_dropped
                ));
            }
            if parts.is_empty() {
                Some("🔁 Nothing failed or dropped to retry.".to_string())
            } else {
                Some(format!("🔁 Retry triggered: {}.", parts.join(", ")))
            }
        }
        "reset_ok" => {
            let cleared = ctx
                .db
                .call(move |conn| Ok(store::reset_caught(conn, g)?))
                .await?;
            info!(guild = g, cleared, admin = %i.user.id, "snail leaderboard reset from dashboard");
            Some(format!(
                "✅ Reset the snail leaderboard (cleared {}). Saved links and pictures stay.",
                count(cleared, "snail")
            ))
        }
        "refresh" => None,
        _ => return Err(user_error("That backfill button is out of date.")),
    };
    let draft = render_dashboard(ctx, guild, notice.as_deref()).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

/// Lists channels that couldn't be read due to missing access (up to 10 shown).
fn describe_failed_channels(channels: &[(u64, String)]) -> String {
    if channels.is_empty() {
        return String::new();
    }
    const MAX_CHANNELS: usize = 10;
    let mut items: Vec<String> = channels
        .iter()
        .take(MAX_CHANNELS)
        .map(|(id, name)| {
            if name.is_empty() {
                format!("<#{id}>")
            } else {
                format!("<#{id}> (`#{name}`)")
            }
        })
        .collect();
    if channels.len() > MAX_CHANNELS {
        items.push(format!("…and {} more", channels.len() - MAX_CHANNELS));
    }
    format!("\n\n**Unreadable channels:** {}", items.join(", "))
}

fn describe(s: &CrawlStatus) -> String {
    let state = if s.channels == 0 {
        "not started"
    } else if s.running {
        "running"
    } else if s.finished == s.channels {
        "finished"
    } else {
        "paused"
    };
    let mut text = format!(
        "**Snail backfill: {state}**\nChannels and threads: {} of {} done\n\
         Messages read: {}, pictures hashed: {}",
        s.finished, s.channels, s.messages, s.pictures
    );
    if s.failed > 0 {
        text.push_str(&format!("\n{} couldn't be read (no access).", s.failed));
    }
    text
}

/// Pictures dropped after their last try, per host: "Dropped after 3 tries:
/// `pbs.twimg.com` (50x), `cdn.discordapp.com` (2x)". Empty when none were.
fn describe_dropped(hosts: &[(String, u64)]) -> String {
    if hosts.is_empty() {
        return String::new();
    }
    let mut list: Vec<String> = hosts
        .iter()
        .take(MAX_HOSTS)
        .map(|(host, count)| format!("`{host}` ({count}x)"))
        .collect();
    if hosts.len() > MAX_HOSTS {
        list.push(format!("{} more hosts", hosts.len() - MAX_HOSTS));
    }
    format!(
        "\n\n**Dropped after {} tries:** {}",
        store::MAX_ATTEMPTS,
        list.join(", ")
    )
}

/// Hosts shown in the failed pictures list.
const MAX_HOSTS: usize = 10;

/// The failed pictures grouped by host, so a provider with trouble stands out. Empty when
/// nothing failed.
fn describe_failures(hosts: &[HostFailures]) -> String {
    if hosts.is_empty() {
        return String::new();
    }
    let waiting: u64 = hosts.iter().map(|h| h.waiting).sum();
    let mut text = format!("\n\n**Pictures that failed to download:** {waiting} waiting to retry");
    for h in hosts.iter().take(MAX_HOSTS) {
        let mut error: String = h.error.chars().take(80).collect();
        if error.len() < h.error.len() {
            error.push('…');
        }
        text.push_str(&format!(
            "\n- `{}`: {} (last error: {error})",
            h.host, h.waiting
        ));
    }
    if hosts.len() > MAX_HOSTS {
        text.push_str(&format!("\n…and {} more hosts.", hosts.len() - MAX_HOSTS));
    }
    text
}

/// Every channel and thread with messages that `[features.snails]` allows: text, news,
/// voice and stage chats, plus active and archived threads (forum posts are threads too).
async fn list_channels(ctx: &BotCtx, guild: GuildId) -> Result<Vec<(u64, String)>> {
    let channels = ctx
        .http
        .guild_channels(guild)
        .await
        .context("listing the server's channels")?
        .models()
        .await?;
    let gate = ctx.gate("snails");
    let mut found = Vec::new();
    let mut archived_targets = Vec::new();
    for channel in &channels {
        if matches!(
            channel.kind,
            ChannelType::GuildText
                | ChannelType::GuildAnnouncement
                | ChannelType::GuildVoice
                | ChannelType::GuildStageVoice
        ) && ctx.allows_with_parent("snails", Some(guild), channel.id, None)
        {
            found.push(thread_entry(channel));
        }
        if matches!(
            channel.kind,
            ChannelType::GuildText | ChannelType::GuildAnnouncement | ChannelType::GuildForum
        ) && !gate.deny_channels.contains(&channel.id.get())
        {
            archived_targets.push((
                channel.id,
                channel.name.as_deref().unwrap_or_default().to_string(),
            ));
        }
    }
    let archived_results: Vec<Vec<(u64, String)>> = stream::iter(archived_targets)
        .map(|(channel_id, channel_name)| async move {
            let mut entries = Vec::new();
            for private in [false, true] {
                match archived_threads(ctx, channel_id, private).await {
                    Ok(threads) => {
                        for thread in &threads {
                            if ctx.allows_with_parent(
                                "snails",
                                Some(guild),
                                thread.id,
                                Some(channel_id),
                            ) {
                                entries.push(thread_entry(thread));
                            }
                        }
                    }
                    // Private archived threads need Manage Threads; without it they're skipped.
                    Err(err) => debug!("no archived threads for #{channel_name}: {err}"),
                }
            }
            entries
        })
        .buffer_unordered(4)
        .collect()
        .await;
    for entries in archived_results {
        found.extend(entries);
    }
    let active = ctx
        .http
        .active_threads(guild)
        .await
        .context("listing active threads")?
        .model()
        .await?;
    for thread in &active.threads {
        if ctx.allows_with_parent("snails", Some(guild), thread.id, thread.parent_id) {
            found.push(thread_entry(thread));
        }
    }
    found.sort();
    found.dedup_by_key(|(id, _)| *id);
    Ok(found)
}

/// First unfinished crawl channel that `[features.snails]` still allows.
#[cfg(test)]
fn next_allowed_channel(
    unfinished: &[(u64, Option<u64>)],
    allows: impl Fn(ChannelId) -> bool,
) -> Option<(u64, Option<u64>)> {
    unfinished
        .iter()
        .copied()
        .find(|&(channel, _)| allows(ChannelId::new(channel)))
}

fn thread_entry(channel: &Channel) -> (u64, String) {
    (channel.id.get(), channel.name.clone().unwrap_or_default())
}

/// All archived threads of a channel. Discord pages them by archive time.
async fn archived_threads(
    ctx: &BotCtx,
    channel: ChannelId,
    private: bool,
) -> anyhow::Result<Vec<Channel>> {
    let mut threads: Vec<Channel> = Vec::new();
    let mut before: Option<String> = None;
    loop {
        let page = if private {
            let request = ctx.http.private_archived_threads(channel).limit(100);
            match &before {
                Some(before) => request.before(before).await?,
                None => request.await?,
            }
        } else {
            let request = ctx.http.public_archived_threads(channel).limit(100);
            match &before {
                Some(before) => request.before(before).await?,
                None => request.await?,
            }
        };
        let page = page.model().await?;
        let oldest = page.threads.last().and_then(|t| {
            let time = t.thread_metadata.as_ref()?.archive_timestamp;
            Some(time.iso_8601().to_string())
        });
        let more = page.has_more.unwrap_or(false);
        threads.extend(page.threads);
        match oldest {
            Some(time) if more && before.as_deref() != Some(time.as_str()) => before = Some(time),
            _ => return Ok(threads),
        }
    }
}

/// Starts the crawl for a server unless it's already running here.
pub fn spawn_worker(ctx: &BotCtx, guild: GuildId) {
    let Some(mut guard) = WorkerGuard::acquire(guild.get()) else {
        return;
    };
    let ctx = ctx.clone();
    ctx.tasks.clone().spawn(async move {
        if let Err(err) = crawl(&ctx, guild, &mut guard).await {
            warn!(guild = guild.get(), "snail backfill stopped: {err:#}");
        }
    });
}

/// Why a page couldn't be read.
enum PageError {
    /// The bot can't read this channel; skip it.
    NoAccess(String),
    /// Anything else (network, Discord trouble): try again later.
    Retry(anyhow::Error),
}

async fn crawl(ctx: &BotCtx, guild: GuildId, guard: &mut WorkerGuard) -> Result<()> {
    let g = guild.get();
    loop {
        if ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let (running, unfinished) = ctx
            .db
            .read(move |conn| {
                Ok((
                    store::is_running(conn, g)?,
                    store::unfinished_crawl_channels(conn, g)?,
                ))
            })
            .await?;
        let next = if running {
            let mut found = None;
            for &(ch, before) in &unfinished {
                if ctx
                    .allows_async("snails", Some(guild), ChannelId::new(ch))
                    .await
                {
                    found = Some((ch, before));
                    break;
                }
            }
            found
        } else {
            None
        };
        let Some((channel, before)) = next else {
            if running {
                ctx.db
                    .call(move |conn| Ok(store::set_running(conn, g, false)?))
                    .await?;
                info!(guild = g, "snail backfill finished");
            }
            guard.release();
            // An admin may have pressed start again just before this; then keep going.
            let again = ctx
                .db
                .read(move |conn| Ok(store::is_running(conn, g)?))
                .await?;
            if again && guard.try_reacquire() {
                continue;
            }
            return Ok(());
        };
        match read_page(ctx, guild, ChannelId::new(channel), before).await {
            Ok(()) => {}
            Err(PageError::NoAccess(error)) => {
                debug!(channel, "snail backfill can't read this channel: {error}");
                ctx.db
                    .call(move |conn| Ok(store::crawl_failed(conn, channel, &error)?))
                    .await?;
            }
            Err(PageError::Retry(err)) => {
                warn!(
                    channel,
                    "snail backfill page failed, retrying in a minute: {err:#}"
                );
                tokio::select! {
                    _ = ctx.shutdown.cancelled() => {}
                    _ = tokio::time::sleep(RETRY_AFTER) => {}
                }
            }
        }
    }
}

/// Reads and indexes one page of a channel, then saves the place.
async fn read_page(
    ctx: &BotCtx,
    guild: GuildId,
    channel: ChannelId,
    before: Option<u64>,
) -> std::result::Result<(), PageError> {
    let page = match before {
        Some(before) => Page::Before(MessageId::new(before)),
        None => Page::Newest,
    };
    let messages = match get_messages(&ctx.http, channel, page, PAGE).await {
        Ok(messages) => messages,
        Err(err) => {
            return Err(if is_no_access(&err) {
                PageError::NoAccess(format!("{err:#}"))
            } else {
                PageError::Retry(err)
            });
        }
    };
    // Newest first, so the last one is where the next page starts.
    let oldest = messages.last().map(|m| m.id.get());
    let newest = messages.first().map(|m| m.id.get());
    let finished = messages.len() < PAGE as usize;

    let candidate_ids: Vec<u64> = messages
        .iter()
        .filter(|m| !m.author.bot && collect::has_content(m))
        .map(|m| m.id.get())
        .collect();
    let existing = if candidate_ids.is_empty() {
        HashSet::new()
    } else {
        ctx.db
            .read(move |conn| Ok(store::existing_messages(conn, &candidate_ids)?))
            .await
            .map_err(PageError::Retry)?
    };

    let jobs: Vec<_> = messages
        .iter()
        .filter(|m| !m.author.bot && collect::has_content(m) && !existing.contains(&m.id.get()))
        .map(|msg| index::prepare_unindexed_message(guild, msg))
        .collect();
    let prepared: Vec<_> = stream::iter(jobs)
        .buffer_unordered(PARALLEL)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .flatten()
        .collect();
    let mut to_save = Vec::with_capacity(prepared.len());
    let mut pictures = 0usize;
    for (indexed, pic_count) in prepared {
        to_save.push(indexed);
        pictures += pic_count;
    }

    let (id, count) = (channel.get(), messages.len());
    let now = Utc::now().timestamp();
    ctx.db
        .call(move |conn| {
            commit_backfill_page(
                conn,
                &BackfillPageCommit {
                    channel_id: id,
                    to_save: &to_save,
                    newest,
                    oldest,
                    msg_count: count,
                    pictures,
                    finished,
                    now,
                },
            )?;
            Ok(())
        })
        .await
        .map_err(PageError::Retry)?;
    Ok(())
}

struct BackfillPageCommit<'a> {
    channel_id: u64,
    to_save: &'a [store::Indexed],
    newest: Option<u64>,
    oldest: Option<u64>,
    msg_count: usize,
    pictures: usize,
    finished: bool,
    now: i64,
}

/// Commits all newly indexed messages of one backfill page along with `crawl_newest` and
/// `crawl_progress` in a single SQLite transaction.
fn commit_backfill_page(
    conn: &mut rusqlite::Connection,
    page: &BackfillPageCommit<'_>,
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for found in page.to_save {
        if !store::is_indexed(&tx, found.message)? {
            store::save(&tx, found, page.now)?;
        }
    }
    if let Some(newest) = page.newest {
        // Where the startup catch-up starts.
        store::crawl_newest(&tx, page.channel_id, newest)?;
    }
    store::crawl_progress(
        &tx,
        page.channel_id,
        page.oldest,
        page.msg_count,
        page.pictures,
        page.finished,
    )?;
    tx.commit()
}

// ---- Startup catch-up ----

/// Catches up every server with backfill history, one after another, in the background.
pub fn spawn_catch_up(ctx: &BotCtx, guilds: Vec<GuildId>) {
    let ctx = ctx.clone();
    ctx.tasks.clone().spawn(async move {
        for guild in guilds {
            if let Err(err) = catch_up(&ctx, guild).await {
                warn!(guild = guild.get(), "snail catch-up stopped: {err:#}");
            }
        }
    });
}

/// Reads what was posted while the bot was offline in a server's crawled channels.
async fn catch_up(ctx: &BotCtx, guild: GuildId) -> Result<()> {
    let g = guild.get();
    let channels = ctx
        .db
        .read(move |conn| Ok(store::catch_up_channels(conn, g)?))
        .await?;
    let mut total = 0;
    for (channel, after) in channels {
        if ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let channel = ChannelId::new(channel);
        if !ctx.allows_async("snails", Some(guild), channel).await {
            continue;
        }
        match catch_up_channel(ctx, guild, channel, after).await {
            Ok(read) => total += read,
            // Deleted, or the bot lost access: nothing to catch up.
            Err(err) if is_no_access(&err) => {
                debug!(channel = channel.get(), "snail catch-up skipped: {err}")
            }
            Err(err) => warn!(channel = channel.get(), "snail catch-up failed: {err:#}"),
        }
    }
    if total > 0 {
        info!(
            guild = g,
            messages = total,
            "snail catch-up read the missed messages"
        );
    }
    Ok(())
}

/// Reads one channel forward from `after`, oldest first so a repost inside the missed
/// stretch still finds its original. Saves its place after every page. Returns how many
/// messages it read.
async fn catch_up_channel(
    ctx: &BotCtx,
    guild: GuildId,
    channel: ChannelId,
    mut after: u64,
) -> anyhow::Result<usize> {
    let mut read = 0;
    loop {
        let mut page =
            get_messages(&ctx.http, channel, Page::After(MessageId::new(after)), PAGE).await?;
        // Discord sends the page newest first.
        page.sort_by_key(|m| m.id);
        let Some(last) = page.last().map(|m| m.id.get()) else {
            return Ok(read);
        };
        for msg in &page {
            if ctx.shutdown.is_cancelled() {
                return Ok(read);
            }
            if msg.author.bot || !collect::has_content(msg) {
                continue;
            }
            // Missed messages are new messages, so they're checked for snails too.
            if let Err(err) = check::on_new_message(ctx, guild, msg, None).await {
                debug!(message = msg.id.get(), "couldn't index: {err:#}");
            }
        }
        read += page.len();
        after = last;
        let id = channel.get();
        ctx.db
            .call(move |conn| Ok(store::crawl_newest(conn, id, last)?))
            .await?;
        if page.len() < PAGE as usize {
            return Ok(read);
        }
    }
}

/// Whether Discord refused the request for good: any 4xx except 429 (slow down). Trying
/// again won't help, unlike a network error or a 5xx.
pub fn is_no_access(err: &anyhow::Error) -> bool {
    error_status(err).is_some_and(|s| (400..500).contains(&s) && s != 429)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text() {
        let mut s = CrawlStatus::default();
        assert!(describe(&s).contains("not started"));
        s.channels = 4;
        s.finished = 1;
        s.running = true;
        assert!(describe(&s).contains("running"));
        s.running = false;
        assert!(describe(&s).contains("paused"));
        s.finished = 4;
        s.failed = 1;
        let text = describe(&s);
        assert!(text.contains("finished") && text.contains("1 couldn't be read"));
    }

    #[test]
    fn dropped_text() {
        assert_eq!(describe_dropped(&[]), "");
        let text = describe_dropped(&[("pbs.twimg.com".into(), 50), ("i.imgur.com".into(), 2)]);
        assert!(
            text.contains("tries:** `pbs.twimg.com` (50x), `i.imgur.com` (2x)"),
            "{text}"
        );
    }

    #[test]
    fn failures_text() {
        assert_eq!(describe_failures(&[]), "");
        let hosts = vec![
            HostFailures {
                host: "pbs.twimg.com".into(),
                waiting: 3,
                error: "HTTP status client error (403 Forbidden)".into(),
            },
            HostFailures {
                host: "cdn.discordapp.com".into(),
                waiting: 1,
                error: "x".repeat(100),
            },
        ];
        let text = describe_failures(&hosts);
        assert!(text.contains("4 waiting to retry"), "{text}");
        assert!(text.contains("`pbs.twimg.com`: 3 (last error: HTTP"));
        assert!(text.contains("`cdn.discordapp.com`: 1 (last error: "));
        assert!(text.contains('…'));
    }

    #[test]
    fn crawl_skips_denied_channels_and_threads() {
        let config = crate::Config::parse(
            r#"
            [features.snails]
            deny_channels = [10, 20]
            "#,
        )
        .unwrap();
        let gate = config.gate("snails");
        let guild = Some(GuildId::new(1));
        let unfinished = vec![(10, None), (21, Some(500)), (30, None)];
        // Channel 10 is denied directly; thread 21's parent 20 is denied; 30 is allowed.
        let next = next_allowed_channel(&unfinished, |ch| {
            let parent = (ch.get() == 21).then_some(ChannelId::new(20));
            gate.allows(guild, ch, parent)
        });
        assert_eq!(next, Some((30, None)));
    }

    #[test]
    fn worker_guard_releases_on_drop_and_prevents_duplicates() {
        let g = 9_888_777;
        let guard = WorkerGuard::acquire(g).expect("first acquire succeeds");
        assert!(WorkerGuard::acquire(g).is_none());
        drop(guard);

        let mut guard2 = WorkerGuard::acquire(g).expect("re-acquire after drop succeeds");
        guard2.release();
        let guard3 = WorkerGuard::acquire(g).expect("acquire after explicit release succeeds");
        // Dropping an already-released guard must not remove another worker's lock.
        drop(guard2);
        assert!(WorkerGuard::acquire(g).is_none());
        drop(guard3);
        assert!(WorkerGuard::acquire(g).is_some());
    }

    #[test]
    fn backfill_v2_draft_toggles_start_resume_and_pause() {
        use twilight_model::channel::message::MessageFlags;

        let idle = CrawlStatus {
            running: false,
            channels: 0,
            finished: 0,
            failed: 0,
            messages: 0,
            pictures: 0,
        };
        let d_idle = build_backfill_v2_draft(&idle, None, &[], &[], &[], None);
        assert!(
            d_idle
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        let j_idle = serde_json::to_value(d_idle.components.unwrap()).unwrap();
        let btns = j_idle[0]["components"][2]["components"].as_array().unwrap();
        assert_eq!(btns.len(), 4);
        assert_eq!(btns[0]["custom_id"], "snails:bf:start");
        assert_eq!(btns[0]["label"], "Start Backfill");
        assert_eq!(btns[1]["custom_id"], "snails:bf:refresh");
        assert_eq!(btns[2]["custom_id"], "snails:bf:reset_ask");
        assert_eq!(btns[3]["custom_id"], "dashboard:home");

        let finished = CrawlStatus {
            running: false,
            channels: 10,
            finished: 10,
            failed: 1,
            messages: 2000,
            pictures: 500,
        };
        let j_done = serde_json::to_value(
            build_backfill_v2_draft(
                &finished,
                None,
                &[(42, "mod-only".into())],
                &[],
                &[("pbs.twimg.com".into(), 3)],
                None,
            )
            .components
            .unwrap(),
        )
        .unwrap();
        let done_btns = j_done[0]["components"][2]["components"].as_array().unwrap();
        assert_eq!(done_btns.len(), 5);
        assert_eq!(done_btns[0]["label"], "Check New Channels");
        assert_eq!(done_btns[2]["custom_id"], "snails:bf:retry");
        assert!(
            j_done[0]["components"][0]["content"]
                .as_str()
                .unwrap()
                .contains("mod-only")
        );

        let paused = CrawlStatus {
            running: false,
            channels: 10,
            finished: 4,
            failed: 0,
            messages: 1000,
            pictures: 200,
        };
        let j_paused = serde_json::to_value(
            build_backfill_v2_draft(&paused, None, &[], &[], &[], None)
                .components
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            j_paused[0]["components"][2]["components"][0]["label"],
            "Resume Backfill"
        );

        let running = CrawlStatus {
            running: true,
            ..paused
        };
        let j_run = serde_json::to_value(
            build_backfill_v2_draft(&running, Some(42), &[], &[], &[], None)
                .components
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            j_run[0]["components"][2]["components"][0]["custom_id"],
            "snails:bf:pause"
        );
        assert!(
            j_run[0]["components"][0]["content"]
                .as_str()
                .unwrap()
                .contains("<#42>")
        );
    }

    #[test]
    fn commit_backfill_page_saves_batch_and_skips_already_indexed_messages() {
        use super::super::fingerprint::{Fingerprint, HASH_BYTES, HASHES};
        use crate::core::db::test_connection;

        let mut conn = test_connection("snails", store::MIGRATIONS);
        {
            let tx = conn.transaction().unwrap();
            store::add_crawl_channels(&tx, 1, &[(20, "general".into())]).unwrap();
            let pre_existing = store::Indexed {
                guild: 1,
                channel: 20,
                message: 100,
                author: 7,
                links: vec!["x:existing".into()],
                pictures: Vec::new(),
                failed: Vec::new(),
                waiting: Vec::new(),
            };
            store::save(&tx, &pre_existing, 1000).unwrap();
            tx.commit().unwrap();
        }

        let fp = Fingerprint {
            aspect: 1.0,
            hashes: vec![0x33; HASHES * HASH_BYTES],
        };
        let to_save = vec![
            // Message 100 was already indexed; commit_backfill_page must not overwrite it.
            store::Indexed {
                guild: 1,
                channel: 20,
                message: 100,
                author: 7,
                links: vec!["x:overwritten".into()],
                pictures: Vec::new(),
                failed: Vec::new(),
                waiting: Vec::new(),
            },
            store::Indexed {
                guild: 1,
                channel: 20,
                message: 101,
                author: 8,
                links: vec!["x:new".into()],
                pictures: vec![store::StoredPicture {
                    position: 0,
                    source: "cdn/101.png".into(),
                    fp,
                }],
                failed: Vec::new(),
                waiting: Vec::new(),
            },
        ];

        commit_backfill_page(
            &mut conn,
            &BackfillPageCommit {
                channel_id: 20,
                to_save: &to_save,
                newest: Some(102),
                oldest: Some(99),
                msg_count: 50,
                pictures: 1,
                finished: false,
                now: 2000,
            },
        )
        .unwrap();

        assert_eq!(store::message_links(&conn, 100).unwrap(), ["x:existing"]);
        assert_eq!(store::message_links(&conn, 101).unwrap(), ["x:new"]);
        assert_eq!(store::message_pictures(&conn, 101).unwrap().len(), 1);
        let status = store::crawl_status(&conn, 1).unwrap();
        assert_eq!(status.messages, 50);
        assert_eq!(status.pictures, 1);
        assert_eq!(
            next_allowed_channel(&store::unfinished_crawl_channels(&conn, 1).unwrap(), |_| {
                true
            }),
            Some((20, Some(99)))
        );
    }
}
