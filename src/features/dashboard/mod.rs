//! `/dashboard`: unified ephemeral Components V2 hub for personal and server collections.
//!
//! Aggregates tabs contributed by enabled features via [`Feature::dashboard_summaries`] and
//! [`Feature::render_dashboard_tab`] (Reminders, Routines, Pages, Memory, Timezone, Help)
//! with zero cross-feature imports.

use async_trait::async_trait;
use tracing::warn;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::message::component::ButtonStyle;

use crate::core::interaction::{Choice, Typed, choice};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, DashboardCtx, DashboardGroup,
    DashboardSummary, Feature, Respond as _, Result, user_error,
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

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "dashboard",
    desc = "Your personal tools, server admin panels, and help in one place"
)]
pub struct DashboardCommand {
    /// Jump straight to a specific section (leave empty for the overview)
    #[command(autocomplete = true)]
    section: Option<String>,
}

#[async_trait]
impl Feature for Dashboard {
    fn name(&self) -> &'static str {
        "dashboard"
    }

    fn commands(&self) -> Vec<Command> {
        vec![
            Command::slash::<DashboardCommand>(|ctx| Box::pin(run(ctx)))
                .autocomplete(|ctx, typed| Box::pin(autocomplete(ctx, typed))),
        ]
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
        if action == "home" || action == "refresh" {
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

async fn autocomplete(ctx: CommandCtx, typed: Typed) -> Result<Vec<Choice>> {
    let req = DashboardCtx {
        user: ctx.author_id(),
        guild: ctx.guild_id(),
        channel: ctx.channel_id(),
        thread_parent: ctx.thread_parent_id(),
    };
    let (summaries, _) = collect_summaries(&ctx.bot, &req).await;
    Ok(section_choices(&summaries, &typed.value))
}

fn section_choices(summaries: &[DashboardSummary], query: &str) -> Vec<Choice> {
    let needle = query.trim().to_lowercase();
    summaries
        .iter()
        .filter(|item| {
            needle.is_empty()
                || item.tab.key.to_lowercase().contains(&needle)
                || item.tab.label.to_lowercase().contains(&needle)
        })
        .take(25)
        .map(|item| {
            let label =
                crate::util::shorten(&format!("{} {}", item.tab.emoji, item.tab.label), 100);
            choice(label, item.tab.key.to_string())
        })
        .collect()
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
    let draft = match section.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(sec) => open_tab(&ctx.bot, &req, sec).await?,
        None => render_overview(&ctx.bot, &req).await?,
    };
    ctx.send(draft).await?;
    Ok(())
}

pub async fn open_tab(ctx: &BotCtx, req: &DashboardCtx, tab: &str) -> Result<Draft> {
    let resolved_parent = ctx
        .resolve_thread_parent_async(req.guild, req.channel, req.thread_parent)
        .await;
    let normalized = tab.trim().to_lowercase();
    for feature in ctx.features.iter() {
        if !ctx.allows_with_parent(feature.name(), req.guild, req.channel, resolved_parent) {
            continue;
        }
        if let Some(draft) = feature.render_dashboard_tab(ctx, req, &normalized).await? {
            return Ok(draft);
        }
    }
    Err(user_error(
        "That dashboard section isn't available in this channel.",
    ))
}

pub async fn collect_summaries(
    ctx: &BotCtx,
    req: &DashboardCtx,
) -> (Vec<DashboardSummary>, Vec<&'static str>) {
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
    let mut failed = Vec::new();
    for (name, res) in results {
        match res {
            Ok(items) => summaries.extend(items),
            Err(err) => {
                warn!(feature = name, "dashboard summary failed: {err:#}");
                failed.push(name);
            }
        }
    }
    summaries.sort_by_key(|s| (s.tab.group, s.tab.order, s.tab.key));
    (summaries, failed)
}

pub async fn render_overview(ctx: &BotCtx, req: &DashboardCtx) -> Result<Draft> {
    let (summaries, failed) = collect_summaries(ctx, req).await;
    let role = ViewerRole::of(ctx, req.user);
    Ok(build_overview_draft(
        &ctx.bot_name,
        role,
        req.guild.is_some(),
        &summaries,
        &failed,
    ))
}

/// Splits a button group into balanced rows (max 5 per row).
fn balanced_chunk_size(len: usize) -> usize {
    if len <= 5 || len >= 9 {
        5
    } else if len <= 6 {
        3
    } else {
        4
    }
}

fn build_overview_draft(
    bot_name: &str,
    role: ViewerRole,
    in_guild: bool,
    summaries: &[DashboardSummary],
    failed: &[&str],
) -> Draft {
    let mut children = Vec::new();

    if summaries.is_empty() && failed.is_empty() {
        children.push(v2_text(format!(
            "## 🎛️ {bot_name} Dashboard\nNo dashboard sections are enabled in this channel."
        )));
    } else {
        let mut lines = vec![format!("## 🎛️ {bot_name} Dashboard")];
        match (role, in_guild) {
            (ViewerRole::Owner, true) => lines.push(
                "-# 👑 Owner view — personal tools, server admin panels, and bot status."
                    .to_string(),
            ),
            (ViewerRole::Owner, false) => lines.push(
                "-# 👑 Owner view (DM) — personal tools, DM workspace, and bot status.".to_string(),
            ),
            (ViewerRole::Admin, true) => lines.push(
                "-# 🛡️ Admin view — personal tools and server management panels.".to_string(),
            ),
            (ViewerRole::Admin, false) => {
                lines.push("-# 🛡️ Admin view (DM) — personal tools and DM workspace.".to_string())
            }
            (ViewerRole::User, _) => {
                lines.push("-# Pick a section below to inspect or manage.".to_string());
            }
        }

        let personal: Vec<&DashboardSummary> = summaries
            .iter()
            .filter(|s| s.tab.group == DashboardGroup::Personal)
            .collect();
        let elevated: Vec<&DashboardSummary> = summaries
            .iter()
            .filter(|s| s.tab.group != DashboardGroup::Personal)
            .collect();

        if !personal.is_empty() {
            lines.push(String::new());
            for item in &personal {
                lines.push(format!(
                    "{} **{}** — {}",
                    item.tab.emoji, item.tab.label, item.detail
                ));
            }
        }
        if !elevated.is_empty() {
            lines.push("\n**Admin & System**".to_string());
            for item in &elevated {
                lines.push(format!(
                    "{} **{}** — {}",
                    item.tab.emoji, item.tab.label, item.detail
                ));
            }
        }
        if !failed.is_empty() {
            lines.push(format!(
                "\n-# ⚠️ Temporarily unavailable: {}",
                failed.join(", ")
            ));
        }

        children.push(v2_text(lines.join("\n")));
        children.push(v2_separator());

        // Keep Personal rows separate from Admin/Owner rows so admin tools never interleave
        // with Help or personal tabs. Respect Discord's 5-action-row limit cleanly.
        let mut button_rows: Vec<Vec<_>> = Vec::new();
        if !personal.is_empty() {
            let chunk = balanced_chunk_size(personal.len());
            for slice in personal.chunks(chunk) {
                button_rows.push(
                    slice
                        .iter()
                        .map(|item| {
                            button(
                                format!("dashboard:tab:{}", item.tab.key),
                                item.tab.label,
                                ButtonStyle::Secondary,
                            )
                            .emoji(emoji(item.tab.emoji))
                        })
                        .collect(),
                );
            }
        }
        if !elevated.is_empty() {
            let chunk = balanced_chunk_size(elevated.len());
            for slice in elevated.chunks(chunk) {
                button_rows.push(
                    slice
                        .iter()
                        .map(|item| {
                            button(
                                format!("dashboard:tab:{}", item.tab.key),
                                item.tab.label,
                                ButtonStyle::Secondary,
                            )
                            .emoji(emoji(item.tab.emoji))
                        })
                        .collect(),
                );
            }
        }

        // Attach Refresh on the last row if it fits (<5 buttons), else as its own row.
        let refresh_btn =
            button("dashboard:refresh", "Refresh", ButtonStyle::Secondary).emoji(emoji("🔄"));
        if let Some(last) = button_rows.last_mut()
            && last.len() < 5
        {
            last.push(refresh_btn);
        } else {
            button_rows.push(vec![refresh_btn]);
        }

        for row in button_rows {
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
        group: DashboardGroup,
    ) -> DashboardSummary {
        DashboardSummary {
            tab: DashboardTab {
                key,
                emoji: icon,
                label,
                order,
                group,
            },
            detail: format!("{label} ready"),
        }
    }

    #[test]
    fn overview_groups_personal_and_admin_tabs_cleanly_with_refresh() {
        let items = vec![
            sample("reminders", "⏰", "Reminders", 10, DashboardGroup::Personal),
            sample("routines", "🗓️", "Routines", 20, DashboardGroup::Personal),
            sample("pages", "🌐", "Pages", 30, DashboardGroup::Personal),
            sample("memory", "🧠", "Memory", 40, DashboardGroup::Personal),
            sample("timezone", "🌍", "Timezone", 50, DashboardGroup::Personal),
            sample("help", "❓", "Help", 55, DashboardGroup::Personal),
        ];
        let draft = build_overview_draft("Vivy", ViewerRole::User, true, &items, &[]);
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
        // TextDisplay + Separator + 2 ActionRows (3, then 3+Refresh=4).
        assert_eq!(children.len(), 4);
        assert_eq!(children[2]["components"].as_array().unwrap().len(), 3);
        assert_eq!(children[3]["components"].as_array().unwrap().len(), 4);
        assert_eq!(
            children[2]["components"][0]["custom_id"],
            "dashboard:tab:reminders"
        );
        assert_eq!(
            children[3]["components"][2]["custom_id"],
            "dashboard:tab:help"
        );
        assert_eq!(
            children[3]["components"][3]["custom_id"],
            "dashboard:refresh"
        );

        let mut owner_items = items;
        owner_items.push(sample(
            "wheel_admin",
            "🎡",
            "Wheel Admin",
            70,
            DashboardGroup::Admin,
        ));
        owner_items.push(sample(
            "snails_backfill",
            "🐌",
            "Snails Backfill",
            75,
            DashboardGroup::Admin,
        ));
        owner_items.push(sample(
            "workspace",
            "📁",
            "Workspace",
            80,
            DashboardGroup::Admin,
        ));
        owner_items.push(sample(
            "status",
            "👑",
            "Bot Status",
            90,
            DashboardGroup::Owner,
        ));
        let owner_draft = build_overview_draft("Vivy", ViewerRole::Owner, true, &owner_items, &[]);
        let oj = serde_json::to_value(owner_draft.components.unwrap()).unwrap();
        let ochildren = oj[0]["components"].as_array().unwrap();
        let text = ochildren[0]["content"].as_str().unwrap();
        assert!(text.contains("Owner view"));
        assert!(text.contains("**Admin & System**"));
        // Personal rows (3, 3) + Admin/Owner row (4 + Refresh = 5).
        assert_eq!(ochildren.len(), 5);
        assert_eq!(ochildren[4]["components"].as_array().unwrap().len(), 5);
        assert_eq!(
            ochildren[4]["components"][0]["custom_id"],
            "dashboard:tab:wheel_admin"
        );
        assert_eq!(
            ochildren[4]["components"][3]["custom_id"],
            "dashboard:tab:status"
        );
        assert_eq!(
            ochildren[4]["components"][4]["custom_id"],
            "dashboard:refresh"
        );

        let choices = section_choices(&owner_items, "work");
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].name, "📁 Workspace");
    }

    #[test]
    fn command_is_valid_discord_definition() {
        let cmd = Dashboard.commands();
        assert_eq!(cmd.len(), 1);
        assert_eq!(cmd[0].definition.name, "dashboard");
        assert!(twilight_validate::command::command(&cmd[0].definition).is_ok());
    }
}
