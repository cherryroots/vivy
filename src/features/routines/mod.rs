//! Proactive scheduled agent tasks (`routines`): Vivy wakes up on a schedule, checks or
//! researches something with web search and read-only tools, and posts an update (or stays
//! silent when `only_if_triggered` is set and nothing changed).
//!
//! Pieces:
//! - `store.rs`: SQLite migrations and queries (`routines_tasks`, `routines_runs`)
//! - `tools.rs`: chat tools (`schedule_routine`, `edit_routine`, `list_routines`, `cancel_routine`, `pause_routine`, `resume_routine`)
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
use std::time::{Duration, Instant};

use anyhow::bail;
use async_trait::async_trait;
use chrono::Utc;
use chrono_tz::Tz;
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};
use twilight_model::channel::message::MessageFlags;

use self::scheduler::{InFlight, InFlightGuard, RunOutcome, RunProgress};
use self::ui::Action;
use crate::ai::ToolDef;
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, Feature, Respond as _, Response, Result, Stat,
    settings as user_settings, user_error,
};
use crate::util::discord::{Draft, UserId, no_pings};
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
static IN_FLIGHT: OnceLock<InFlight> = OnceLock::new();

/// Minimum gap between live progress edits on the `/routines` interaction message.
const PROGRESS_EDIT_INTERVAL: Duration = Duration::from_millis(1500);

pub(super) fn shared_in_flight() -> InFlight {
    IN_FLIGHT.get_or_init(InFlight::default).clone()
}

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

pub struct Routines {
    /// Wakes the scheduler whenever a routine is added, resumed, paused, or deleted.
    wake: Arc<Notify>,
    /// Shared per-task in-flight guard between the scheduler loop, `/routines`, and manual `Run` clicks.
    in_flight: InFlight,
}

impl Default for Routines {
    fn default() -> Self {
        Self {
            wake: Arc::new(Notify::new()),
            in_flight: shared_in_flight(),
        }
    }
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
            "edit_routine" => Some("🗓️ Updating a routine…"),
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
        let (changed, text) = tools::run(ctx, asker, &self.in_flight, name, args).await?;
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
        let task = load_managed_task(ctx, i, id, ManageAction::Control).await?;
        if task.paused {
            return Err(user_error(format!("Routine #{id} is already paused.")));
        }
        ctx.db.call(move |conn| Ok(store::pause(conn, id)?)).await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine paused");

        if is_ephemeral_list(i) {
            let draft = render_list(
                ctx,
                i,
                &self.in_flight,
                Some(&format!("⏸️ Routine #{id} paused.")),
            )
            .await?;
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
        let task = load_managed_task(ctx, i, id, ManageAction::Trigger).await?;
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

        let draft = render_list(
            ctx,
            i,
            &self.in_flight,
            Some(&format!("▶️ Routine #{id} resumed.")),
        )
        .await?;
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn cancel_button(&self, ctx: &BotCtx, i: &ComponentInteraction, id: i64) -> Result<()> {
        let _task = load_managed_task(ctx, i, id, ManageAction::Control).await?;
        ctx.db
            .call(move |conn| Ok(store::delete(conn, id)?))
            .await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine cancelled");

        if is_ephemeral_list(i) {
            let draft = render_list(
                ctx,
                i,
                &self.in_flight,
                Some(&format!("🗑 Routine #{id} cancelled.")),
            )
            .await?;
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
        let task = load_managed_task(ctx, i, id, ManageAction::Trigger).await?;
        if ctx.ai.chat().is_none() {
            return Err(user_error("No AI model is configured right now."));
        }

        // Acquire the per-task guard before responding so the initial UI update immediately
        // reflects the running state and prevents concurrent double-clicks.
        let Some(guard) = InFlightGuard::acquire(&self.in_flight, id) else {
            let draft = render_list(
                ctx,
                i,
                &self.in_flight,
                Some(&format!("⏳ Routine #{id} is already running right now.")),
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        };

        let started_instant = Instant::now();
        let started_unix = Utc::now().timestamp();
        let initial_step = match task.watch_url.as_deref() {
            Some(url) => format!("🔍 Checking {}…", watch::display_host(url)),
            None => "💭 Thinking…".to_string(),
        };
        let initial_note = ui::running_note(id, started_unix, &initial_step, 0);
        let initial_draft = render_list(ctx, i, &self.in_flight, Some(&initial_note)).await?;
        i.create_response(ctx, Response::UpdateMessage(initial_draft))
            .await?;

        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let progress_task = tokio::spawn(forward_progress(
            ctx.clone(),
            i.clone(),
            self.in_flight.clone(),
            id,
            started_unix,
            initial_note,
            progress_rx,
        ));

        let result = scheduler::run_now(ctx, task, &self.in_flight, guard, Some(progress_tx)).await;
        // `progress_tx` was moved into `run_now` and is now dropped; wait for the updater
        // task to exit so a late progress edit can never overwrite the final result.
        let _ = progress_task.await;

        let elapsed = ui::format_duration(started_instant.elapsed());
        let note = format_run_result(id, &elapsed, result);
        self.wake.notify_one();
        let draft = render_list(ctx, i, &self.in_flight, Some(&note)).await?;
        if let Err(err) = i.edit_response(ctx, draft).await {
            debug!(routine = id, "final routine list edit failed: {err:#}");
        }
        Ok(())
    }
}

fn format_run_result(id: i64, elapsed: &str, result: Result<RunOutcome>) -> String {
    match result {
        Ok(RunOutcome::Notified {
            channel_id,
            message_url,
            tool_calls,
            files,
        }) => {
            let stats = ui::run_stats_suffix(tool_calls, files);
            let jump = message_url
                .as_deref()
                .map(|url| format!(" ([jump](<{url}>))"))
                .unwrap_or_default();
            format!("⚡ Ran routine #{id} in {elapsed}{stats} — posted to <#{channel_id}>{jump}.")
        }
        Ok(RunOutcome::Silent { note, tool_calls }) => {
            let stats = ui::run_stats_suffix(tool_calls, 0);
            match note {
                Some(reason) => format!(
                    "🤫 Ran routine #{id} in {elapsed}{stats} — nothing new to report: {reason}"
                ),
                None => format!(
                    "🤫 Ran routine #{id} in {elapsed}{stats} — nothing new to report (`NO_NOTIFY`)."
                ),
            }
        }
        Ok(RunOutcome::Unchanged) => {
            format!(
                "🔍 Checked watch URL for routine #{id} in {elapsed} — nothing changed ($0 AI cost)."
            )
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
            format!("⏭️ Routine #{id} was cancelled or paused while running ({elapsed}).")
        }
        Err(err) => format!(
            "⚠️ Routine #{id} failed after {elapsed}: {}",
            shorten(&format!("{err:#}"), 260)
        ),
    }
}

/// Streams throttled live progress updates onto the `/routines` interaction message while
/// a manual run is in flight, coalescing rapid bursts and stopping cleanly when the run ends.
async fn forward_progress(
    ctx: BotCtx,
    i: ComponentInteraction,
    in_flight: InFlight,
    id: i64,
    started_unix: i64,
    mut last_shown: String,
    mut rx: mpsc::UnboundedReceiver<RunProgress>,
) {
    let mut last_edit = Instant::now();
    loop {
        let Some(mut latest) = rx.recv().await else {
            return;
        };
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        let mut note = ui::running_note(id, started_unix, &latest.status, latest.tool_calls);
        if note == last_shown {
            continue;
        }

        let wait = PROGRESS_EDIT_INTERVAL.saturating_sub(last_edit.elapsed());
        if !wait.is_zero() {
            let sleep = tokio::time::sleep(wait);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    msg = rx.recv() => match msg {
                        Some(ev) => latest = ev,
                        None => return,
                    }
                }
            }
            note = ui::running_note(id, started_unix, &latest.status, latest.tool_calls);
            if note == last_shown {
                continue;
            }
        }

        match render_list(&ctx, &i, &in_flight, Some(&note)).await {
            Ok(draft) => {
                if let Err(err) = i.edit_response(&ctx, draft).await {
                    debug!(routine = id, "stopping routine progress edits: {err:#}");
                    return;
                }
                last_shown = note;
                last_edit = Instant::now();
            }
            Err(err) => {
                debug!(routine = id, "rendering routine progress failed: {err:#}");
                return;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ManageAction {
    /// Pause or cancel: creator, or a bot admin/owner in a server.
    Control,
    /// Manual run or resume: creator, or a bot admin/owner in a server (owner-authored
    /// routines require a bot owner).
    Trigger,
}

/// Loads routine `id` and enforces guild/DM scope match and action-appropriate authorization.
async fn load_managed_task(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    id: i64,
    action: ManageAction,
) -> Result<store::RoutineTask> {
    let task = ctx
        .db
        .call(move |conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or_else(|| user_error("That routine has already finished or been cancelled."))?;
    let caller = i.user.id;
    if task.guild_id != i.guild_id.map(|g| g.get())
        || (task.guild_id.is_none() && task.user_id != caller.get())
    {
        return Err(user_error(
            "That routine has already finished or been cancelled.",
        ));
    }
    let is_admin = ctx.is_admin(caller);
    let is_owner = ctx.is_owner(caller);
    let author_is_owner = ctx.is_owner(UserId::new(task.user_id));
    let allowed = match action {
        ManageAction::Control => store::can_manage(&task, caller.get(), is_admin || is_owner),
        ManageAction::Trigger => {
            store::can_trigger(&task, caller.get(), is_admin, is_owner, author_is_owner)
        }
    };
    if !allowed {
        let msg = match action {
            ManageAction::Trigger if author_is_owner => format!(
                "Only <@{}> (the bot owner) can run or resume routine #{id}.",
                task.user_id
            ),
            _ => format!(
                "Only <@{}> or a bot admin can manage routine #{id}.",
                task.user_id
            ),
        };
        return Err(user_error(msg));
    }
    Ok(task)
}

fn is_ephemeral_list(i: &ComponentInteraction) -> bool {
    i.message
        .flags
        .is_some_and(|flags| flags.contains(MessageFlags::EPHEMERAL))
}

async fn render_list(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    in_flight: &InFlight,
    note: Option<&str>,
) -> Result<Draft> {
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
    let running = scheduler::snapshot(in_flight);
    let (text, rows) = ui::list_message(&tasks, note, zone, show_owners, &running);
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

    #[test]
    fn format_run_result_covers_notified_silent_and_errors() {
        let notified = format_run_result(
            3,
            "12.4s",
            Ok(RunOutcome::Notified {
                channel_id: 99,
                message_url: Some("https://discord.com/channels/1/99/555".into()),
                tool_calls: 2,
                files: 1,
            }),
        );
        assert_eq!(
            notified,
            "⚡ Ran routine #3 in 12.4s (2 tools, 1 file) — posted to <#99> ([jump](<https://discord.com/channels/1/99/555>))."
        );

        let silent_with_note = format_run_result(
            4,
            "3.1s",
            Ok(RunOutcome::Silent {
                note: Some("no new releases".into()),
                tool_calls: 1,
            }),
        );
        assert_eq!(
            silent_with_note,
            "🤫 Ran routine #4 in 3.1s (1 tool) — nothing new to report: no new releases"
        );

        let silent_plain = format_run_result(
            4,
            "2.0s",
            Ok(RunOutcome::Silent {
                note: None,
                tool_calls: 0,
            }),
        );
        assert_eq!(
            silent_plain,
            "🤫 Ran routine #4 in 2.0s — nothing new to report (`NO_NOTIFY`)."
        );

        let failed = format_run_result(5, "8.2s", Err(anyhow::anyhow!("boom")));
        assert_eq!(failed, "⚠️ Routine #5 failed after 8.2s: boom");
    }
}
