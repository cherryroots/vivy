//! Snails: spotting reposts. A "snail" is someone posting a link or picture the server has
//! already seen.
//!
//! Every new message's links and pictures are saved as it arrives, and a new message that
//! repeats an earlier post is counted (quietly, for the control panel and `/snails top`). "Check Snail" (right-click a
//! message → Apps) lists the earlier posts of the same thing. `/snails backfill` reads the
//! server's older history, but only when an admin starts it; after that, each start catches
//! up on what those channels got while the bot was offline.
//!
//! Edits are read again (links and pictures added count, removed ones stop counting), and
//! deleted messages are forgotten. A snail that gets deleted stays counted as caught: it was
//! posted. Pictures that fail to download are retried later and listed by host in
//! `/snails backfill status`.
//!
//! - `links.rs`: links to keys, so mirrors and tracking junk share one key (pure)
//! - `fingerprint.rs`: picture fingerprints and the detail check (pure)
//! - `collect.rs`: which links and pictures of a message count (pure)
//! - `store.rs`: the tables and queries
//! - `index.rs`: downloading and saving one message
//! - `check.rs`: the Check Snail command
//! - `board.rs`: `/snails top`, the leaderboard, and `/snails reset`
//! - `backfill.rs`: `/snails backfill`, the history crawl and the startup catch-up
//! - `retry.rs`: trying failed pictures again

mod backfill;
mod board;
mod check;
mod collect;
mod fingerprint;
pub mod index;
pub mod links;
mod retry;
pub mod store;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::util::discord::{ChannelId, GuildId, Message, MessageId, get_message};
use async_trait::async_trait;
use chrono::Utc;
use serde::Deserialize;
use tracing::{debug, info, warn};

use crate::ai::ToolDef;
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, Result, Stat, user_error,
};
use crate::util::discord::Draft;
use crate::util::media;
use serde_json::Value;

/// How long after a new message it's read again for late link previews.
const PREVIEW_RECHECK: Duration = Duration::from_secs(12);
/// How long the link and picture totals on the status picture are reused before they're
/// counted again. Counting reads both whole tables; the graphs only sample every 15 minutes.
const TOTALS_FOR: Duration = Duration::from_secs(15 * 60);

/// `[features.snails]` settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// How old a message may be and still count as a snail, in days. The backfill and its
    /// catch-up reach old messages, and reposting is about now.
    pub count_within_days: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            count_within_days: 7,
        }
    }
}

/// The settings, read the first time they're needed.
fn settings(ctx: &BotCtx) -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(|| {
        ctx.config.feature("snails").unwrap_or_else(|err| {
            warn!("snails use their default settings: {err:#}");
            Settings::default()
        })
    })
}

/// (links, pictures, crawl channels finished, crawl channels), from `store::stats`.
type Totals = (u64, u64, u64, u64);

#[derive(Default)]
pub struct Snails {
    /// New messages waiting for their late link preview recheck. An edit or delete event
    /// takes it off, and the recheck is skipped.
    waiting: Mutex<HashSet<u64>>,
    /// Per-message generation and deleted state, so a slow in-flight sync never overwrites
    /// a newer edit or resurrects a deleted message.
    tracker: Arc<index::MessageTracker>,
    /// The totals for the status picture, and when they were counted.
    totals: Mutex<Option<(Instant, Totals)>>,
}

#[async_trait]
impl Feature for Snails {
    fn name(&self) -> &'static str {
        "snails"
    }

    fn commands(&self) -> Vec<Command> {
        vec![check::check_snail(), board::snails()]
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![board::leaderboard_tool_def()]
    }

    fn tool_status(&self, tool: &str, _args: &Value) -> Option<&'static str> {
        (tool == board::LEADERBOARD_TOOL).then_some("🐌 Checking snail leaderboard…")
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<String> {
        if name != board::LEADERBOARD_TOOL {
            anyhow::bail!("snails has no tool named {name}");
        }
        let Some(guild) = asker.guild else {
            return Err(user_error(
                "Snail leaderboards are only tracked in servers.",
            ));
        };
        board::run_leaderboard_tool(ctx, guild, args).await
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        let Some(guild) = req.guild else {
            return Ok(Vec::new());
        };
        if !ctx.can_admin(req.user) {
            return Ok(Vec::new());
        }
        let detail = backfill::dashboard_summary(ctx, guild).await?;
        Ok(vec![DashboardSummary {
            tab: DashboardTab {
                key: "snails_backfill",
                emoji: "🐌",
                label: "Snails Backfill",
                order: 75,
                group: DashboardGroup::Admin,
            },
            detail,
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "snails_backfill" {
            return Ok(None);
        }
        let Some(guild) = req.guild else {
            return Err(user_error("Snails Backfill is only available in a server."));
        };
        if !ctx.can_admin(req.user) {
            return Err(user_error("Only bot admins can open Snails Backfill."));
        }
        Ok(Some(backfill::render_dashboard(ctx, guild, None).await?))
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    /// Drops saved links that no longer count (once, after an update), carries on with
    /// crawls an admin started before the restart, catches up channels crawled before, and
    /// starts retrying failed pictures. Never starts a new crawl.
    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        let dropped = ctx
            .db
            .call(|conn| Ok(store::drop_old_links(conn, links::is_known_site_key)?))
            .await?;
        if dropped > 0 {
            info!("snails: dropped {dropped} saved links that no longer count");
        }
        let (running, crawled) = ctx
            .db
            .call(|conn| Ok((store::running_guilds(conn)?, store::crawled_guilds(conn)?)))
            .await?;
        let gate = ctx.gate(self.name());
        for guild in running {
            let guild = GuildId::new(guild);
            if gate.allows_guild(guild) {
                backfill::spawn_worker(ctx, guild);
            }
        }
        let crawled = crawled
            .into_iter()
            .map(GuildId::new)
            .filter(|&guild| gate.allows_guild(guild))
            .collect();
        backfill::spawn_catch_up(ctx, crawled);
        retry::spawn(ctx);
        Ok(())
    }

    /// Saves a new message's links and pictures right away, then reads it once more a bit
    /// later: Discord adds link previews (and their pictures) a few seconds after the
    /// message. That usually arrives as an edit too, so the recheck is skipped when the edit
    /// was read first, or when every link already has its preview. (Reading twice would be
    /// harmless, only wasted: only what's new is checked and a message counts once.)
    async fn on_message(&self, ctx: &BotCtx, msg: &Message) -> Result<()> {
        let Some(guild) = msg.guild_id else {
            return Ok(());
        };
        if !collect::has_content(msg) {
            return Ok(());
        }
        // Noted before saving, so an edit or delete that arrives while this downloads still counts.
        let id = msg.id.get();
        let Some(guard) = self.tracker.begin_sync(id) else {
            return Ok(());
        };
        let recheck = msg.embeds.len() < media::preview_links(msg).len();
        if recheck {
            self.waiting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id);
        }
        if let Err(err) = check::on_new_message(ctx, guild, msg, Some(&guard)).await {
            warn!("couldn't save the message's links and pictures: {err:#}");
        }
        drop(guard);
        if !recheck {
            return Ok(());
        }
        tokio::select! {
            _ = ctx.shutdown.cancelled() => {}
            _ = tokio::time::sleep(PREVIEW_RECHECK) => {}
        }
        // Still waiting unless an edit or delete event arrived in the meantime.
        let still_waiting = self
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if !still_waiting || ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let Some(guard) = self.tracker.begin_sync(id) else {
            return Ok(());
        };
        match get_message(&ctx.http, msg.channel_id, msg.id).await {
            Ok(fresh) => {
                if let Err(err) = check::on_new_message(ctx, guild, &fresh, Some(&guard)).await {
                    warn!("couldn't save the message's late link previews: {err:#}");
                }
            }
            // Deleted in the meantime: on_messages_deleted forgets it.
            Err(err) => debug!("couldn't read the message again for link previews: {err}"),
        }
        Ok(())
    }

    /// An edit (or a link preview Discord added later): reads the message again so added
    /// links and pictures count and removed ones stop counting.
    async fn on_message_edit(&self, ctx: &BotCtx, msg: &Message) -> Result<()> {
        let Some(guild) = msg.guild_id else {
            return Ok(());
        };
        if msg.author.bot {
            return Ok(());
        }
        // Skip the database when the message has nothing to index now and had nothing before
        // (nor an in-flight sync that could still be downloading).
        let may_have_content = !media::links(&msg.content).is_empty()
            || !msg.embeds.is_empty()
            || !msg.attachments.is_empty();
        let id = msg.id.get();
        // This read is newer than the recheck would be, so a waiting recheck is skipped.
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if !may_have_content
            && !self.tracker.is_in_flight(id)
            && !ctx
                .db
                .call(move |conn| Ok(store::is_indexed(conn, id)?))
                .await?
        {
            return Ok(());
        }
        let Some(guard) = self.tracker.begin_sync(id) else {
            return Ok(());
        };
        if let Err(err) = check::on_new_message(ctx, guild, msg, Some(&guard)).await {
            warn!("couldn't save an edited message's links and pictures: {err:#}");
        }
        Ok(())
    }

    /// Deleted messages stop counting as earlier posts. Snails already counted stay counted.
    async fn on_messages_deleted(
        &self,
        ctx: &BotCtx,
        _channel: ChannelId,
        messages: &[MessageId],
    ) -> Result<()> {
        let ids: Vec<u64> = messages.iter().map(|m| m.get()).collect();
        self.mark_deleted(&ids);
        ctx.db
            .call(move |conn| Ok(store::forget_all(conn, &ids)?))
            .await
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if let Some(tok) = action.strip_prefix("callout:") {
            return check::handle_callout(ctx, interaction, tok).await;
        }
        if let Some(tab) = action.strip_prefix("tab:") {
            return board::handle_tab(ctx, interaction, tab).await;
        }
        if let Some(tab) = action.strip_prefix("reset:") {
            return board::handle_reset_ask(ctx, interaction, tab).await;
        }
        if let Some(rest) = action.strip_prefix("resetok:") {
            return board::handle_reset_confirm(ctx, interaction, rest).await;
        }
        if action == "resetno" {
            return board::handle_reset_cancel(ctx, interaction).await;
        }
        if let Some(bf) = action.strip_prefix("bf:") {
            return backfill::handle_component(ctx, interaction, bf).await;
        }
        Err(crate::core::user_error("That button is out of date."))
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let week_ago = Utc::now().timestamp() - 7 * 86_400;
        let caught = ctx
            .db
            .call(move |conn| Ok(store::caught_since(conn, week_ago)?))
            .await?;
        let (links, pictures, finished, channels) = self.totals(ctx).await?;
        let mut stats = vec![
            Stat::new("Caught this week", caught),
            Stat::new("Links", links),
            Stat::new("Pictures", pictures),
        ];
        if channels > 0 {
            stats.push(Stat::new(
                "Backfill",
                format!("{finished}/{channels} channels"),
            ));
        }
        Ok(stats)
    }
}

impl Snails {
    /// Cancels any waiting preview rechecks and invalidates in-flight syncs for deleted
    /// messages.
    fn mark_deleted(&self, ids: &[u64]) {
        {
            let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
            for &id in ids {
                waiting.remove(&id);
            }
        }
        for &id in ids {
            self.tracker.mark_deleted(id);
        }
    }

    /// The totals, counted again at most every [`TOTALS_FOR`]. The status picture asks
    /// every minute.
    async fn totals(&self, ctx: &BotCtx) -> Result<Totals> {
        if let Some((at, totals)) = *self.totals.lock().unwrap_or_else(|e| e.into_inner())
            && at.elapsed() < TOTALS_FOR
        {
            return Ok(totals);
        }
        let totals = ctx.db.call(|conn| Ok(store::stats(conn)?)).await?;
        *self.totals.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), totals));
        Ok(totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_clears_waiting_and_invalidates_in_flight_sync() {
        let snails = Snails::default();
        snails.waiting.lock().unwrap().insert(10);
        snails.waiting.lock().unwrap().insert(20);
        let guard = snails.tracker.begin_sync(10).unwrap();

        snails.mark_deleted(&[10]);

        assert!(!snails.waiting.lock().unwrap().contains(&10));
        assert!(snails.waiting.lock().unwrap().contains(&20));
        assert!(!guard.is_current());
    }
}
