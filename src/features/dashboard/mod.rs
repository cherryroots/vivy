//! `/dashboard`: unified ephemeral Components V2 hub for personal and server collections.
//!
//! Aggregates tabs contributed by enabled features via [`Feature::dashboard_summaries`] and
//! [`Feature::render_dashboard_tab`] (Reminders, Routines, Pages, Memory, Timezone, Help)
//! with zero cross-feature imports.

use async_trait::async_trait;
use tracing::warn;
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::channel::message::component::ButtonStyle;

use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, DashboardCtx, DashboardSummary, Feature,
    Respond as _, Result, user_error,
};
use crate::util::discord::{
    Draft, VIVY_TEAL, button, buttons, emoji, no_pings, v2_container, v2_separator, v2_text,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerRole {
    User,
    Admin,
    Owner,
}

impl ViewerRole {
    fn of(ctx: &BotCtx, user: crate::util::discord::UserId) -> Self {
        if ctx.is_owner(user) {
            Self::Owner
        } else if ctx.is_admin(user) {
            Self::Admin
        } else {
            Self::User
        }
    }
}

pub struct Dashboard;

#[derive(CommandOption, CreateOption, Debug, Clone, Copy)]
pub enum DashboardSection {
    #[option(name = "Reminders", value = "reminders")]
    Reminders,
    #[option(name = "Routines", value = "routines")]
    Routines,
    #[option(name = "Pages", value = "pages")]
    Pages,
    #[option(name = "Memory", value = "memory")]
    Memory,
    #[option(name = "Timezone", value = "timezone")]
    Timezone,
    #[option(name = "Help", value = "help")]
    Help,
}

impl DashboardSection {
    fn key(self) -> &'static str {
        match self {
            Self::Reminders => "reminders",
            Self::Routines => "routines",
            Self::Pages => "pages",
            Self::Memory => "memory",
            Self::Timezone => "timezone",
            Self::Help => "help",
        }
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "dashboard",
    desc = "Manage your reminders, routines, pages, memory, timezone, and help in one place"
)]
pub struct DashboardCommand {
    /// Jump straight to a specific section (leave empty for the overview)
    section: Option<DashboardSection>,
}

#[async_trait]
impl Feature for Dashboard {
    fn name(&self) -> &'static str {
        "dashboard"
    }

    fn commands(&self) -> Vec<Command> {
        vec![Command::slash::<DashboardCommand>(|ctx| Box::pin(run(ctx)))]
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        let req = DashboardCtx {
            user: interaction.user.id,
            guild: interaction.guild_id,
            channel: interaction.channel_id,
            thread_parent: interaction.thread_parent_id,
        };
        if action == "home" {
            interaction.defer(ctx).await?;
            let draft = render_overview(ctx, &req).await?;
            interaction.edit_response(ctx, draft).await?;
            return Ok(());
        }
        if let Some(tab) = action.strip_prefix("tab:") {
            interaction.defer(ctx).await?;
            let draft = open_tab(ctx, &req, tab).await?;
            interaction.edit_response(ctx, draft).await?;
            return Ok(());
        }
        Err(user_error("That dashboard button is out of date."))
    }
}

async fn run(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let DashboardCommand { section } = ctx.parse()?;
    ctx.defer().await?;
    let req = DashboardCtx {
        user: ctx.author_id(),
        guild: ctx.guild_id(),
        channel: ctx.channel_id(),
        thread_parent: ctx.thread_parent_id(),
    };
    let draft = match section {
        Some(sec) => open_tab(&ctx.bot, &req, sec.key()).await?,
        None => render_overview(&ctx.bot, &req).await?,
    };
    ctx.send(draft).await?;
    Ok(())
}

async fn open_tab(ctx: &BotCtx, req: &DashboardCtx, tab: &str) -> Result<Draft> {
    let resolved_parent = ctx
        .resolve_thread_parent_async(req.guild, req.channel, req.thread_parent)
        .await;
    for feature in ctx.features.iter() {
        if !ctx.allows_with_parent(feature.name(), req.guild, req.channel, resolved_parent) {
            continue;
        }
        if let Some(draft) = feature.render_dashboard_tab(ctx, req, tab).await? {
            return Ok(draft);
        }
    }
    Err(user_error(
        "That dashboard section isn't enabled in this channel.",
    ))
}

async fn render_overview(ctx: &BotCtx, req: &DashboardCtx) -> Result<Draft> {
    let resolved_parent = ctx
        .resolve_thread_parent_async(req.guild, req.channel, req.thread_parent)
        .await;
    let allowed: Vec<_> = ctx
        .features
        .iter()
        .filter(|feature| {
            ctx.allows_with_parent(feature.name(), req.guild, req.channel, resolved_parent)
        })
        .cloned()
        .collect();
    let results = futures::future::join_all(allowed.iter().map(|feature| {
        let name = feature.name();
        async move { (name, feature.dashboard_summaries(ctx, req).await) }
    }))
    .await;
    let mut summaries = Vec::new();
    for (name, res) in results {
        match res {
            Ok(items) => summaries.extend(items),
            Err(err) => warn!(feature = name, "dashboard summary failed: {err:#}"),
        }
    }
    summaries.sort_by_key(|s| (s.tab.order, s.tab.key));
    let role = ViewerRole::of(ctx, req.user);
    Ok(build_overview_draft(&ctx.bot_name, role, &summaries))
}

fn build_overview_draft(bot_name: &str, role: ViewerRole, summaries: &[DashboardSummary]) -> Draft {
    let mut children = Vec::new();

    if summaries.is_empty() {
        children.push(v2_text(format!(
            "## 🎛️ {bot_name} Dashboard\nNo dashboard sections are enabled in this channel."
        )));
    } else {
        let mut lines = vec![format!("## 🎛️ {bot_name} Dashboard")];
        match role {
            ViewerRole::Owner => lines.push(
                "-# 👑 Owner view — includes your personal tools, server admin panels, and bot status."
                    .to_string(),
            ),
            ViewerRole::Admin => lines.push(
                "-# 🛡️ Admin view — includes your personal tools and server management controls."
                    .to_string(),
            ),
            ViewerRole::User => {
                lines.push("Pick a section below to inspect or manage:".to_string());
            }
        }
        lines.push(String::new());
        for item in summaries {
            lines.push(format!(
                "{} **{}** — {}",
                item.tab.emoji, item.tab.label, item.detail
            ));
        }
        children.push(v2_text(lines.join("\n")));
        children.push(v2_separator());

        // Arrange buttons cleanly: <=5 on 1 row, 6 as 3+3, 7-8 as 4+3/4+4, 9-10 as 5+4/5+5.
        let chunk_size = if summaries.len() <= 5 || summaries.len() >= 9 {
            5
        } else if summaries.len() <= 6 {
            3
        } else {
            4
        };
        for chunk in summaries.chunks(chunk_size) {
            let row = chunk.iter().map(|item| {
                button(
                    format!("dashboard:tab:{}", item.tab.key),
                    item.tab.label,
                    ButtonStyle::Secondary,
                )
                .emoji(emoji(item.tab.emoji))
            });
            children.push(buttons(row));
        }
    }

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(VIVY_TEAL), children)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::DashboardTab;
    use twilight_model::channel::message::MessageFlags;

    fn sample(
        key: &'static str,
        icon: &'static str,
        label: &'static str,
        order: u8,
    ) -> DashboardSummary {
        DashboardSummary {
            tab: DashboardTab {
                key,
                emoji: icon,
                label,
                order,
            },
            detail: format!("{label} ready"),
        }
    }

    #[test]
    fn overview_splits_six_and_eight_tabs_into_balanced_rows_with_role_banner() {
        let items = vec![
            sample("reminders", "⏰", "Reminders", 10),
            sample("routines", "🗓️", "Routines", 20),
            sample("pages", "🌐", "Pages", 30),
            sample("memory", "🧠", "Memory", 40),
            sample("timezone", "🌍", "Timezone", 50),
            sample("help", "❓", "Help", 60),
        ];
        let draft = build_overview_draft("Vivy", ViewerRole::User, &items);
        assert!(
            draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        assert!(
            draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::EPHEMERAL))
        );
        let j = serde_json::to_value(draft.components.unwrap()).unwrap();
        let children = j[0]["components"].as_array().unwrap();
        // TextDisplay + Separator + 2 ActionRows of 3 buttons each.
        assert_eq!(children.len(), 4);
        assert_eq!(children[2]["components"].as_array().unwrap().len(), 3);
        assert_eq!(children[3]["components"].as_array().unwrap().len(), 3);
        assert_eq!(
            children[2]["components"][0]["custom_id"],
            "dashboard:tab:reminders"
        );
        assert_eq!(
            children[3]["components"][2]["custom_id"],
            "dashboard:tab:help"
        );

        let mut owner_items = items;
        owner_items.push(sample("wheel_admin", "🎡", "Wheel Admin", 55));
        owner_items.push(sample("status", "👑", "Bot Status", 70));
        let owner_draft = build_overview_draft("Vivy", ViewerRole::Owner, &owner_items);
        let oj = serde_json::to_value(owner_draft.components.unwrap()).unwrap();
        let ochildren = oj[0]["components"].as_array().unwrap();
        assert!(
            ochildren[0]["content"]
                .as_str()
                .unwrap()
                .contains("Owner view")
        );
        assert_eq!(ochildren[2]["components"].as_array().unwrap().len(), 4);
        assert_eq!(ochildren[3]["components"].as_array().unwrap().len(), 4);

        owner_items.push(sample("snails_backfill", "🐌", "Snails Backfill", 58));
        let nine_draft = build_overview_draft("Vivy", ViewerRole::Owner, &owner_items);
        let nj = serde_json::to_value(nine_draft.components.unwrap()).unwrap();
        let nchildren = nj[0]["components"].as_array().unwrap();
        assert_eq!(nchildren.len(), 4);
        assert_eq!(nchildren[2]["components"].as_array().unwrap().len(), 5);
        assert_eq!(nchildren[3]["components"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn command_is_valid_discord_definition() {
        let cmd = Dashboard.commands();
        assert_eq!(cmd.len(), 1);
        assert_eq!(cmd[0].definition.name, "dashboard");
        assert!(twilight_validate::command::command(&cmd[0].definition).is_ok());
    }
}
