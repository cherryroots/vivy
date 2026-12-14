//! Proactive scheduled agent tasks (`routines`): Vivy wakes up on a schedule, checks or
//! researches something with web search and read-only tools, and posts an update (or stays
//! silent when `only_if_triggered` is set and nothing changed).
//!
//! Pieces:
//! - `store.rs`: SQLite migrations and queries (`routines_tasks`, `routines_runs`)
//! - `tools.rs`: chat tools (`schedule_routine`, `list_routines`, `cancel_routine`)
//! - `commands.rs`: `/routines` slash command
//! - `ui.rs`: plain notification messages, `/routines` list, buttons and custom IDs
//! - `scheduler.rs`: background loop, safe read-only tool runner, `NO_NOTIFY`, auto-pause

mod commands;
mod scheduler;
mod store;
mod tools;
mod ui;
mod watch;

use std::sync::{Arc, OnceLock};

use anyhow::bail;
use async_trait::async_trait;
use chrono::Utc;
use chrono_tz::Tz;
use serde::Deserialize;
use tokio::sync::Notify;
use tracing::{info, warn};
use twilight_model::channel::message::MessageFlags;

use self::scheduler::{InFlight, RunOutcome};
use self::ui::Action;
use crate::ai::ToolDef;
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, Feature, Respond as _, Response, Result, Stat,
    settings as user_settings, user_error,
};
use crate::util::discord::{Draft, no_pings};
use crate::util::shorten;

/// `[features.routines]` settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Maximum active (non-paused) routines one user may have at a time.
    pub max_active_per_user: usize,
    /// Maximum routine executions per UTC day per guild/DM scope (0 for no limit).
    pub max_runs_per_day: usize,
    /// Minimum allowed interval between recurring routine runs, in minutes.
    pub min_interval_minutes: u64,
    /// Maximum tool-call rounds per routine run.
    pub max_tool_rounds: usize,
    /// Optional AI job name (under `[ai.<provider>.jobs.<job>]`); defaults to `"routines"`.
    pub job: Option<String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            max_active_per_user: 5,
            max_runs_per_day: 24,
            min_interval_minutes: 30,
            max_tool_rounds: 10,
            job: None,
        }
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

pub(super) fn settings(ctx: &BotCtx) -> &'static Settings {
    SETTINGS.get_or_init(|| {
        ctx.config.feature("routines").unwrap_or_else(|err| {
            warn!("routines uses its default settings: {err:#}");
            Settings::default()
        })
    })
}

/// The AI job name for routine runs: configured `settings.job` (if non-empty) or `"routines"`.
pub(super) fn job_name(cfg: &'static Settings) -> &'static str {
    cfg.job
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("routines")
}

#[derive(Default)]
pub struct Routines {
    /// Wakes the scheduler whenever a routine is added, resumed, paused, or deleted.
    wake: Arc<Notify>,
    /// Shared per-task in-flight guard between the scheduler loop and manual `Run` clicks.
    in_flight: InFlight,
}

#[async_trait]
impl Feature for Routines {
    fn name(&self) -> &'static str {
        "routines"
    }

    fn commands(&self) -> Vec<Command> {
        vec![commands::routines()]
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        tools::defs()
    }

    fn tool_status(&self, tool: &str, _args: &serde_json::Value) -> Option<&'static str> {
        match tool {
            "schedule_routine" => Some("🗓️ Scheduling a routine…"),
            "cancel_routine" => Some("🗓️ Cancelling a routine…"),
            "pause_routine" => Some("⏸️ Pausing a routine…"),
            "resume_routine" => Some("▶️ Resuming a routine…"),
            _ => Some("🗓️ Checking routines…"),
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<String> {
        let (changed, text) = tools::run(ctx, asker, name, args).await?;
        if changed {
            self.wake.notify_one();
        }
        Ok(text)
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let day_start = scheduler::utc_day_start(Utc::now().timestamp());
        let stats = ctx
            .db
            .call(move |conn| Ok(store::stats(conn, day_start)?))
            .await?;
        let mut lines = vec![
            Stat::new("Active", stats.active),
            Stat::new("Paused", stats.paused),
        ];
        if let Some(next) = stats.next_run_at {
            lines.push(Stat::new("Next run", format!("<t:{next}:R>")));
        }
        lines.push(Stat::new("Runs today", stats.runs_today));
        Ok(lines)
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        scheduler::spawn(ctx, self.wake.clone(), self.in_flight.clone());
        Ok(())
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        match Action::parse(action) {
            Some(Action::Pause { id }) => self.pause_button(ctx, i, id).await,
            Some(Action::Resume { id }) => self.resume_button(ctx, i, id).await,
            Some(Action::Cancel { id }) => self.cancel_button(ctx, i, id).await,
            Some(Action::Run { id }) => self.run_button(ctx, i, id).await,
            None => bail!("unknown routines action {action:?}"),
        }
    }
}

impl Routines {
    async fn pause_button(&self, ctx: &BotCtx, i: &ComponentInteraction, id: i64) -> Result<()> {
        let task = load_managed_task(ctx, i, id).await?;
        if task.paused {
            return Err(user_error(format!("Routine #{id} is already paused.")));
        }
        ctx.db.call(move |conn| Ok(store::pause(conn, id)?)).await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine paused");

        if is_ephemeral_list(i) {
            let draft = render_list(ctx, i, Some(&format!("⏸️ Routine #{id} paused."))).await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        } else {
            let updated =
                ui::with_status_line(&i.message.content, &format!("⏸️ Routine #{id} paused."));
            let draft = Draft::new()
                .content(updated)
                .components(Vec::new())
                .allowed_mentions(no_pings());
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        }
        Ok(())
    }

    async fn resume_button(&self, ctx: &BotCtx, i: &ComponentInteraction, id: i64) -> Result<()> {
        let task = load_managed_task(ctx, i, id).await?;
        if !task.paused {
            return Err(user_error(format!("Routine #{id} is already active.")));
        }
        let cfg = settings(ctx);
        let owner = task.user_id;
        let active = ctx
            .db
            .call(move |conn| Ok(store::count_active_for_user(conn, owner)?))
            .await?;
        if active >= cfg.max_active_per_user {
            return Err(user_error(format!(
                "Cannot resume routine #{id}: active routine limit ({}) reached. Pause or cancel another routine first.",
                cfg.max_active_per_user
            )));
        }
        let next = scheduler::next_run_on_resume(&task, Utc::now().timestamp());
        ctx.db
            .call(move |conn| Ok(store::resume(conn, id, next)?))
            .await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine resumed");

        let draft = render_list(ctx, i, Some(&format!("▶️ Routine #{id} resumed."))).await?;
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn cancel_button(&self, ctx: &BotCtx, i: &ComponentInteraction, id: i64) -> Result<()> {
        let _task = load_managed_task(ctx, i, id).await?;
        ctx.db
            .call(move |conn| Ok(store::delete(conn, id)?))
            .await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine cancelled");

        if is_ephemeral_list(i) {
            let draft = render_list(ctx, i, Some(&format!("🗑 Routine #{id} cancelled."))).await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        } else {
            let updated =
                ui::with_status_line(&i.message.content, &format!("🗑 Routine #{id} cancelled."));
            let draft = Draft::new()
                .content(updated)
                .components(Vec::new())
                .allowed_mentions(no_pings());
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        }
        Ok(())
    }

    async fn run_button(&self, ctx: &BotCtx, i: &ComponentInteraction, id: i64) -> Result<()> {
        let task = load_managed_task(ctx, i, id).await?;
        if ctx.ai.chat().is_none() {
            return Err(user_error("No AI model is configured right now."));
        }
        // Running a routine calls the AI model and may take longer than Discord's 3s window.
        i.defer(ctx).await?;
        let note = match scheduler::run_now(ctx, task, &self.in_flight).await {
            Ok(RunOutcome::Notified) => format!("⚡ Ran routine #{id} and posted to the channel."),
            Ok(RunOutcome::Silent) => {
                format!("🤫 Ran routine #{id} — nothing new to report (`NO_NOTIFY`).")
            }
            Ok(RunOutcome::Unchanged) => {
                format!("🔍 Checked watch URL for routine #{id} — nothing changed ($0 AI cost).")
            }
            Ok(RunOutcome::BudgetExceeded) => {
                format!("⚠️ Routine #{id} skipped: daily run budget reached for this scope.")
            }
            Ok(RunOutcome::Disabled) => {
                format!("⚠️ Routine #{id} skipped: routines are disabled in that channel.")
            }
            Ok(RunOutcome::AlreadyRunning) => {
                format!("⏳ Routine #{id} is already running right now.")
            }
            Ok(RunOutcome::Skipped) => {
                format!("⏭️ Routine #{id} was cancelled or paused while running.")
            }
            Err(err) => format!(
                "⚠️ Routine #{id} failed: {}",
                shorten(&format!("{err:#}"), 300)
            ),
        };
        self.wake.notify_one();
        let draft = render_list(ctx, i, Some(&note)).await?;
        i.edit_response(ctx, draft).await?;
        Ok(())
    }
}

/// Loads routine `id` and enforces guild-scope match and creator-or-admin authorization.
async fn load_managed_task(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    id: i64,
) -> Result<store::RoutineTask> {
    let task = ctx
        .db
        .call(move |conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or_else(|| user_error("That routine has already finished or been cancelled."))?;
    if task.guild_id != i.guild_id.map(|g| g.get()) {
        return Err(user_error(
            "That routine has already finished or been cancelled.",
        ));
    }
    let is_admin = ctx.is_admin(i.user.id);
    if !store::can_manage(&task, i.user.id.get(), is_admin) {
        return Err(user_error(format!(
            "Only <@{}> or a bot admin can manage routine #{id}.",
            task.user_id
        )));
    }
    Ok(task)
}

fn is_ephemeral_list(i: &ComponentInteraction) -> bool {
    i.message
        .flags
        .is_some_and(|flags| flags.contains(MessageFlags::EPHEMERAL))
}

async fn render_list(ctx: &BotCtx, i: &ComponentInteraction, note: Option<&str>) -> Result<Draft> {
    let user = i.user.id;
    let guild = i.guild_id.map(|g| g.get());
    let is_admin = ctx.is_admin(user);
    let show_owners = is_admin && guild.is_some();
    let tasks = ctx
        .db
        .call(move |conn| {
            if let Some(guild_id) = guild
                && is_admin
            {
                Ok(store::list_for_guild(conn, guild_id)?)
            } else {
                Ok(store::list_for_user(conn, user.get(), guild)?)
            }
        })
        .await?;
    let zone = user_settings::timezone(&ctx.db, user)
        .await?
        .unwrap_or(Tz::UTC);
    let (text, rows) = ui::list_message(&tasks, note, zone, show_owners);
    Ok(Draft::new()
        .content(text)
        .components(rows)
        .allowed_mentions(no_pings()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_defaults_match_spec() {
        let cfg: Settings = toml::from_str("enabled = true").unwrap();
        assert_eq!(cfg.max_active_per_user, 5);
        assert_eq!(cfg.max_runs_per_day, 24);
        assert_eq!(cfg.min_interval_minutes, 30);
        assert_eq!(cfg.max_tool_rounds, 10);
        assert_eq!(cfg.job, None);
    }

    #[test]
    fn settings_accepts_custom_job_and_limits() {
        let cfg: Settings = toml::from_str(
            r#"
            max_active_per_user = 3
            max_runs_per_day = 12
            min_interval_minutes = 60
            max_tool_rounds = 6
            job = "routines_fast"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.max_active_per_user, 3);
        assert_eq!(cfg.max_runs_per_day, 12);
        assert_eq!(cfg.min_interval_minutes, 60);
        assert_eq!(cfg.max_tool_rounds, 6);
        assert_eq!(cfg.job.as_deref(), Some("routines_fast"));
    }
}
