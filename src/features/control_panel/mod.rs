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

#[async_trait]
impl Feature for ControlPanel {
    fn name(&self) -> &'static str {
        "control_panel"
    }

    fn migrations(&self) -> &'static [&'static str] {
        status::MIGRATIONS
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
            tab: DashboardTab {
                key: "status",
                emoji: "👑",
                label: "Bot Status",
                order: 90,
                group: DashboardGroup::Owner,
            },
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
            let draft = status::render_owner_status_v2(ctx).await;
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
