//! The movie wheel: a betting game for movie night. Admins put people on the wheel, players
//! claim money each round and bet on who wins, and admins set the winner.
//!
//! This file only wires the feature into the bot. The pieces live next to it:
//!
//! - `ledger.rs`: the money rules (pure, no Discord or database)
//! - `store.rs`: the tables and queries
//! - `actions.rs`: the buttons, menus and bet modal
//! - `ui.rs`: the status buttons, menus and modal, and their IDs
//! - `render.rs`: the round as a picture
//! - `graph.rs`: the season balance history line chart
//! - `names.rs`: display names for the stored user IDs
//! - `admin.rs`: ephemeral Components V2 admin panel (`/wheel admin` & `⚙️ Admin` button)
//! - `commands.rs`: `/wheel status`, `/wheel history`, `/wheel admin`
//! - `tools.rs`: `get_wheel_status` for chat

mod actions;
mod admin;
mod commands;
pub mod graph;
pub mod ledger;
mod names;
mod render;
#[cfg(test)]
mod sim;
pub mod store;
mod tools;
pub mod ui;

use async_trait::async_trait;
use tracing::warn;

use crate::ai::{ToolConcurrency, ToolDef};
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, ModalInteraction, Result, Stat, user_error,
};
use crate::util::discord::{Draft, GuildId};

pub struct Wheel;

fn wheel_admin_tab() -> DashboardTab {
    DashboardTab {
        key: "wheel_admin",
        emoji: "🎡",
        label: "Wheel Admin",
        order: 70,
        group: DashboardGroup::Admin,
    }
}

#[async_trait]
impl Feature for Wheel {
    fn name(&self) -> &'static str {
        "wheel"
    }

    fn commands(&self) -> Vec<Command> {
        vec![commands::wheel()]
    }

    fn dashboard_tabs(&self, ctx: &BotCtx, req: &DashboardCtx) -> Vec<DashboardTab> {
        if req.guild.is_none() || !ctx.can_admin(req.user) {
            return Vec::new();
        }
        vec![wheel_admin_tab()]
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
        let detail = admin::dashboard_summary(ctx, guild).await?;
        Ok(vec![DashboardSummary {
            tab: wheel_admin_tab(),
            detail,
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "wheel_admin" {
            return Ok(None);
        }
        let Some(guild) = req.guild else {
            return Err(user_error("Wheel Admin is only available in a server."));
        };
        if !ctx.can_admin(req.user) {
            return Err(user_error("Only bot admins can open Wheel Admin."));
        }
        Ok(Some(admin::render_home_for_dashboard(ctx, guild).await?))
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        tools::defs()
    }

    fn tool_status(&self, _tool: &str, _args: &serde_json::Value) -> Option<&'static str> {
        Some("🎡 Checking the wheel…")
    }

    fn tool_concurrency(&self, tool: &str, _args: &serde_json::Value) -> ToolConcurrency {
        if tool == "get_wheel_status" {
            ToolConcurrency::ReadOnly
        } else {
            ToolConcurrency::Mutating
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        _name: &str,
        args: &serde_json::Value,
    ) -> Result<String> {
        tools::run(ctx, asker, args).await
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        // Reading the fonts and looking up names take a while; do it now rather than on the
        // first button press, which Discord only waits 3 seconds for.
        tokio::task::spawn_blocking(crate::util::svg::load_fonts);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let games = ctx
                .db
                .read(|conn| {
                    let mut games = Vec::new();
                    for (guild, season) in store::active_seasons(conn)? {
                        let season = store::load_season(conn, season)?;
                        games.push((GuildId::new(guild), ledger::users(&season)));
                    }
                    Ok(games)
                })
                .await;
            match games {
                Ok(games) => {
                    for (guild, users) in games {
                        names::warm(&ctx, guild, users).await;
                    }
                }
                Err(err) => warn!("couldn't look up the wheel players' names: {err:#}"),
            }
        });
        Ok(())
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let stats = ctx.db.read(|conn| Ok(store::stats(conn)?)).await?;
        Ok(vec![
            Stat::new("Games", stats.games),
            Stat::new("Open bets", stats.open_bets),
            Stat::new("Rounds played", stats.rounds_played),
        ])
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        actions::on_component(ctx, interaction, action).await
    }

    async fn on_modal(
        &self,
        ctx: &BotCtx,
        interaction: &ModalInteraction,
        action: &str,
    ) -> Result<()> {
        actions::on_modal(ctx, interaction, action).await
    }
}
