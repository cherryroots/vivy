//! Control panel: a status message in a Discord channel that the bot keeps up to date.
//!
//! The other half of the control panel, the log channel, is part of the core logging setup
//! (`core::logging`), so it also works when this feature is turned off.

mod history;
mod render;
mod status;

use std::sync::{Arc, LazyLock};

use anyhow::bail;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::sync::Notify;
use tracing::{Instrument as _, info_span};

use crate::core::logging::error_stats;
use crate::core::{
    BotCtx, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary, DashboardTab,
    Feature, Respond as _, Response, Result, user_error,
};
use crate::util::discord::{ChannelId, Draft};

/// Shared wakeup trigger between `ControlPanel::on_component` (`🔄 Refresh`) and `status::run`.
static REFRESH: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));

#[derive(Debug, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    /// Channel for the status message. Without one this feature does nothing.
    status_channel: Option<u64>,
    /// Seconds between refreshes. The old key name `status_interval_secs` still works.
    #[serde(alias = "status_interval_secs")]
    status_interval_seconds: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            status_channel: None,
            status_interval_seconds: 60,
        }
    }
}

#[derive(Default)]
pub struct ControlPanel;

fn status_tab() -> DashboardTab {
    DashboardTab {
        key: "status",
        emoji: "👑",
        label: "Bot Status",
        order: 90,
        group: DashboardGroup::Owner,
    }
}

#[async_trait]
impl Feature for ControlPanel {
    fn name(&self) -> &'static str {
        "control_panel"
    }

    fn migrations(&self) -> &'static [&'static str] {
        status::MIGRATIONS
    }

    fn dashboard_tabs(&self, ctx: &BotCtx, req: &DashboardCtx) -> Vec<DashboardTab> {
        if !ctx.is_owner(req.user) {
            return Vec::new();
        }
        vec![status_tab()]
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        if !ctx.is_owner(req.user) {
            return Ok(Vec::new());
        }
        Ok(vec![DashboardSummary {
            tab: status_tab(),
            detail: status::owner_summary_line(ctx),
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "status" {
            return Ok(None);
        }
        if !ctx.is_owner(req.user) {
            return Err(user_error("Only the bot owner can view Bot Status."));
        }
        Ok(Some(status::render_owner_status_v2(ctx).await))
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        let settings: Settings = ctx.config.feature(self.name())?;
        let Some(channel) = settings.status_channel else {
            return Ok(());
        };
        if channel == 0 {
            tracing::warn!("control_panel: ignoring invalid status_channel = 0");
            return Ok(());
        }
        // Discord allows about 5 edits per 5 seconds; stay far below that.
        let interval = settings.status_interval_seconds.max(10);
        let span = info_span!("status", feature = "control_panel");
        let task = status::run(
            ctx.clone(),
            ChannelId::new(channel),
            interval,
            REFRESH.clone(),
        )
        .instrument(span);
        ctx.tasks.spawn(task);
        Ok(())
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if action == "dash_refresh" {
            if !ctx.is_owner(i.user.id) {
                return Err(user_error("Only the bot owner can view Bot Status."));
            }
            i.defer(ctx).await?;
            let draft = status::render_owner_status_v2_fresh(ctx).await;
            i.edit_response(ctx, draft).await?;
            return Ok(());
        }
        if action == "db_maintain" {
            if !ctx.is_owner(i.user.id) {
                return Err(user_error("Only the bot owner can run DB maintenance."));
            }
            i.defer(ctx).await?;
            let report = ctx.db.checkpoint_and_vacuum_online().await?;
            let notice = format!(
                "Report: checkpointed {} pages, vacuumed={}, optimized={}",
                report.wal_checkpointed_pages, report.vacuumed_incremental, report.optimized
            );
            let draft = status::render_owner_status_v2_with_notice(ctx, Some(&notice)).await;
            i.edit_response(ctx, draft).await?;
            return Ok(());
        }
        if !(ctx.is_admin(i.user.id) || ctx.is_owner(i.user.id)) {
            return Err(user_error("Only bot admins can use the control panel."));
        }
        match action {
            "refresh" => {
                REFRESH.notify_one();
                let draft = Draft::new()
                    .content("🔄 Refreshing status panel…")
                    .ephemeral();
                i.create_response(ctx, Response::Message(draft)).await?;
                Ok(())
            }
            "last_error" => {
                let stats = error_stats();
                let draft = status::format_full_last_error(stats.last.as_ref());
                i.create_response(ctx, Response::Message(draft)).await?;
                Ok(())
            }
            _ => bail!("unknown control_panel action {action:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;
    use twilight_cache_inmemory::InMemoryCache;

    use super::*;
    use crate::ai::Ai;
    use crate::core::Timers;
    use crate::core::config::Config;
    use crate::core::db::Db;
    use crate::core::gateway::Gateway;
    use crate::util::discord::{ApplicationId, Http, InteractionId, UserId, test_message};

    async fn test_ctx(owner: UserId, admin: UserId) -> BotCtx {
        let config = Arc::new(Config::parse(&format!("admins = [{}]\n", admin.get())).unwrap());
        BotCtx {
            http: Arc::new(Http::builder().token("Bot test".to_string()).build()),
            cache: Arc::new(InMemoryCache::new()),
            gateway: Arc::new(Gateway::new(Vec::new())),
            application_id: ApplicationId::new(10),
            commands: Arc::new(Vec::new()),
            db: Db::open_in_memory().await.unwrap(),
            config,
            ai: Ai::new(None, None, Vec::new(), Vec::new(), None, None),
            web: reqwest::Client::new(),
            events: broadcast::channel(8).0,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            timers: Timers::default(),
            features: Arc::new(Vec::new()),
            bot_id: UserId::new(11),
            bot_name: "VivyTest".to_string(),
            app_owners: Arc::new(vec![owner]),
            started_at: Utc::now(),
        }
    }

    fn component_for(user: UserId, custom_id: &str) -> ComponentInteraction {
        let user = serde_json::from_value(serde_json::json!({
            "id": user.get().to_string(),
            "username": "tester",
            "discriminator": "0",
            "avatar": null
        }))
        .unwrap();
        ComponentInteraction {
            id: InteractionId::new(50),
            token: "tok".to_string(),
            guild_id: None,
            channel_id: ChannelId::new(100),
            thread_parent_id: None,
            user,
            member: None,
            message: test_message(serde_json::json!({})),
            custom_id: custom_id.to_string(),
            values: Vec::new(),
            resolved: None,
        }
    }

    #[tokio::test]
    async fn dashboard_tabs_only_visible_to_owner() {
        let owner = UserId::new(1);
        let admin = UserId::new(2);
        let regular = UserId::new(3);
        let ctx = test_ctx(owner, admin).await;

        let make_req = |user| DashboardCtx {
            user,
            guild: None,
            channel: ChannelId::new(100),
            thread_parent: None,
        };
        let cp = ControlPanel;
        let owner_tabs = cp.dashboard_tabs(&ctx, &make_req(owner));
        assert_eq!(owner_tabs.len(), 1);
        assert_eq!(owner_tabs[0].key, "status");
        assert_eq!(owner_tabs[0].group, DashboardGroup::Owner);
        assert!(cp.dashboard_tabs(&ctx, &make_req(admin)).is_empty());
        assert!(cp.dashboard_tabs(&ctx, &make_req(regular)).is_empty());
    }

    #[tokio::test]
    async fn db_maintain_rejects_non_owners_including_admins_before_db_work() {
        let owner = UserId::new(1);
        let admin = UserId::new(2);
        let regular = UserId::new(3);
        let ctx = test_ctx(owner, admin).await;
        let cp = ControlPanel;

        for caller in [admin, regular] {
            let interaction = component_for(caller, "control_panel:db_maintain");
            let err = cp
                .on_component(&ctx, &interaction, "db_maintain")
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("Only the bot owner can run DB maintenance"),
                "unexpected error for {caller}: {err:#}"
            );
        }

        // Neither DB writes nor reads ran when authorization failed.
        let snap = ctx.db.stats_snapshot();
        assert_eq!(snap.writes, 0);
        assert_eq!(snap.reads, 0);
    }
}
