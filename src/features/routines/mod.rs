//! Proactive scheduled agent tasks (`routines`): Vivy wakes up on a schedule, checks or
//! researches something with web search and read-only tools, and posts an update (or stays
//! silent when `only_if_triggered` is set and nothing changed).
//!
//! Pieces:
//! - `store.rs`: SQLite migrations and queries (`routines_tasks`, `routines_runs`)
//! - `tools.rs`: unified `routines` chat tool (`schedule`, `edit`, `list`, `pause`, `resume`, `cancel`)
//! - `ui.rs`: plain notification messages, `/dashboard` V2 manager, modals, buttons and custom IDs
//! - `scheduler.rs`: background loop, safe read-only tool runner, `NO_NOTIFY`, auto-pause

pub mod scheduler;
pub mod store;
mod tools;
pub mod ui;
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
use self::store::{PatchOutcome, SchedulePatch, TaskPatch, WatchPatch};
use self::ui::Action;
use self::watch::WatchCheck;
use crate::ai::{ToolConcurrency, ToolDef};
use crate::core::{
    Asker, BotCtx, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, ModalInteraction, Respond as _, Response, Result, Stat,
    settings as user_settings, user_error,
};
use crate::util::discord::{Draft, GuildId, UserId, no_pings};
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

fn routines_tab() -> DashboardTab {
    DashboardTab {
        key: "routines",
        emoji: "🗓️",
        label: "Routines",
        order: 20,
        group: DashboardGroup::Personal,
    }
}

#[async_trait]
impl Feature for Routines {
    fn name(&self) -> &'static str {
        "routines"
    }

    fn dashboard_tabs(&self, _ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        vec![routines_tab()]
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        let user = req.user;
        let guild = req.guild.map(|g| g.get());
        let is_admin = ctx.is_admin(user) || ctx.is_owner(user);
        let tasks = ctx
            .db
            .read(move |conn| {
                if let Some(guild_id) = guild
                    && is_admin
                {
                    Ok(store::list_for_guild(conn, guild_id)?)
                } else {
                    Ok(store::list_for_user(conn, user.get(), guild)?)
                }
            })
            .await?;
        let active: Vec<_> = tasks.iter().filter(|t| !t.paused).collect();
        let paused = tasks.len() - active.len();
        let detail = if tasks.is_empty() {
            "No scheduled routines".to_string()
        } else {
            let mut parts = vec![format!("{} active", active.len())];
            if paused > 0 {
                parts.push(format!("{paused} paused"));
            }
            if let Some(next) = active.iter().map(|t| t.next_run_at).min() {
                parts.push(format!("next <t:{next}:R>"));
            }
            parts.join(" · ")
        };
        Ok(vec![DashboardSummary {
            tab: routines_tab(),
            detail,
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "routines" {
            return Ok(None);
        }
        Ok(Some(
            render_list(ctx, req.user, req.guild, &self.in_flight, 0, None).await?,
        ))
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        tools::defs()
    }

    fn tool_status(&self, tool: &str, args: &serde_json::Value) -> Option<&'static str> {
        let action = match tool {
            "routines" => args["action"].as_str().unwrap_or("list"),
            "schedule_routine" => "schedule",
            "edit_routine" => "edit",
            "cancel_routine" => "cancel",
            "pause_routine" => "pause",
            "resume_routine" => "resume",
            _ => "list",
        };
        match action {
            "schedule" => Some("🗓️ Scheduling a routine…"),
            "edit" => Some("🗓️ Updating a routine…"),
            "cancel" => Some("🗓️ Cancelling a routine…"),
            "pause" => Some("⏸️ Pausing a routine…"),
            "resume" => Some("▶️ Resuming a routine…"),
            _ => Some("🗓️ Checking routines…"),
        }
    }

    fn tool_concurrency(&self, tool: &str, args: &serde_json::Value) -> ToolConcurrency {
        let is_list = tool == "list_routines"
            || (tool == "routines"
                && matches!(
                    args.get("action").and_then(serde_json::Value::as_str),
                    Some("list" | "list_routines")
                ));
        if is_list {
            ToolConcurrency::ReadOnly
        } else {
            ToolConcurrency::Mutating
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
            .read(move |conn| Ok(store::stats(conn, day_start)?))
            .await?;
        let mut lines = vec![
            Stat::new("Active", stats.active),
            Stat::new("Paused", stats.paused),
        ];
        if stats.failing > 0 {
            lines.push(Stat::new("Failing", stats.failing));
        }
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
            Some(Action::Pause { id }) => self.pause_button(ctx, i, id, None).await,
            Some(Action::Resume { id }) => self.resume_button(ctx, i, id, None).await,
            Some(Action::Cancel { id }) => {
                if is_ephemeral_list(i) {
                    self.cancel_button(ctx, i, id, None).await
                } else {
                    let task =
                        load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Control)
                            .await?;
                    i.create_response(
                        ctx,
                        Response::Message(ui::channel_cancel_confirm_draft(&task)),
                    )
                    .await?;
                    Ok(())
                }
            }
            Some(Action::CancelConfirm { id }) => self.confirm_channel_cancel(ctx, i, id).await,
            Some(Action::CancelKeep { id }) => {
                let draft = Draft::new()
                    .v2()
                    .ephemeral()
                    .components(vec![crate::util::discord::v2_container(
                        Some(crate::util::discord::VIVY_TEAL),
                        vec![crate::util::discord::v2_text(format!(
                            "Kept routine **#{id}**."
                        ))],
                    )])
                    .allowed_mentions(no_pings());
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
                Ok(())
            }
            Some(Action::Run { id }) => self.run_button(ctx, i, id, None).await,
            Some(Action::NewModal) => {
                i.create_response(ctx, Response::Modal(ui::create_modal()))
                    .await?;
                Ok(())
            }
            Some(Action::Page { page }) => {
                let draft =
                    render_list(ctx, i.user.id, i.guild_id, &self.in_flight, page, None).await?;
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
                Ok(())
            }
            Some(Action::Select { page }) => {
                let raw = i
                    .values
                    .first()
                    .ok_or_else(|| user_error("Pick a routine first."))?;
                let id: i64 = raw
                    .parse()
                    .map_err(|_| user_error("Invalid routine selection."))?;
                self.show_detail(ctx, i, id, page, None, false).await
            }
            Some(Action::Detail { id, page }) => {
                self.show_detail(ctx, i, id, page, None, false).await
            }
            Some(Action::DetailPause { id, page }) => {
                self.pause_button(ctx, i, id, Some(page)).await
            }
            Some(Action::DetailResume { id, page }) => {
                self.resume_button(ctx, i, id, Some(page)).await
            }
            Some(Action::DetailRun { id, page }) => self.run_button(ctx, i, id, Some(page)).await,
            Some(Action::DetailEdit { id, page }) => self.open_edit_modal(ctx, i, id, page).await,
            Some(Action::DetailPrompt { id, page: _ }) => {
                let task = load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Control)
                    .await?;
                let body = format!(
                    "### 📄 Routine #{} Prompt\n{}",
                    task.id,
                    shorten(&task.prompt, 3800)
                );
                let draft = Draft::new()
                    .v2()
                    .ephemeral()
                    .components(vec![crate::util::discord::v2_container(
                        Some(crate::util::discord::VIVY_TEAL),
                        vec![crate::util::discord::v2_text(body)],
                    )])
                    .allowed_mentions(no_pings());
                i.create_response(ctx, Response::Message(draft)).await?;
                Ok(())
            }
            Some(Action::DetailCancelAsk { id, page }) => {
                self.show_detail(ctx, i, id, page, None, true).await
            }
            Some(Action::DetailCancelConfirm { id, page }) => {
                self.cancel_button(ctx, i, id, Some(page)).await
            }
            None => bail!("unknown routines action {action:?}"),
        }
    }

    async fn on_modal(&self, ctx: &BotCtx, m: &ModalInteraction, action: &str) -> Result<()> {
        if action == "create" {
            return self.submit_create_modal(ctx, m).await;
        }
        let Some((id, page)) = ui::parse_edit_modal(action) else {
            bail!("unknown routines modal {action:?}");
        };
        self.submit_edit_modal(ctx, m, id, page).await
    }
}

impl Routines {
    async fn show_detail(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        page: usize,
        note: Option<&str>,
        confirm_cancel: bool,
    ) -> Result<()> {
        let task = load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Control).await?;
        let draft = render_detail(
            ctx,
            i.user.id,
            i.guild_id,
            &self.in_flight,
            &task,
            page,
            note,
            confirm_cancel,
        )
        .await?;
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn pause_button(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        detail_page: Option<usize>,
    ) -> Result<()> {
        let mut task =
            load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Control).await?;
        if task.paused {
            return Err(user_error(format!("Routine #{id} is already paused.")));
        }
        ctx.db.call(move |conn| Ok(store::pause(conn, id)?)).await?;
        task.paused = true;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine paused");

        if let Some(page) = detail_page {
            let draft = render_detail(
                ctx,
                i.user.id,
                i.guild_id,
                &self.in_flight,
                &task,
                page,
                Some(&format!("⏸️ Routine #{id} paused.")),
                false,
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        } else if is_ephemeral_list(i) {
            let draft = render_list(
                ctx,
                i.user.id,
                i.guild_id,
                &self.in_flight,
                0,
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
                .components(vec![ui::paused_notification_buttons(id)])
                .allowed_mentions(no_pings());
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        }
        Ok(())
    }

    async fn resume_button(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        detail_page: Option<usize>,
    ) -> Result<()> {
        let mut task =
            load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Trigger).await?;
        if !task.paused {
            return Err(user_error(format!("Routine #{id} is already active.")));
        }
        let cfg = settings(ctx);
        let owner = task.user_id;
        let max_active = cfg.max_active_per_user;
        let next = scheduler::next_run_on_resume(&task, Utc::now().timestamp());
        match ctx
            .db
            .call(move |conn| {
                Ok(store::resume_if_under_limit(
                    conn, id, owner, next, max_active,
                )?)
            })
            .await?
        {
            store::ResumeOutcome::Resumed => {}
            store::ResumeOutcome::NotPausedOrMissing => {
                return Err(user_error(format!("Routine #{id} is already active.")));
            }
            store::ResumeOutcome::ActiveLimitReached(_) => {
                return Err(user_error(format!(
                    "Cannot resume routine #{id}: active routine limit ({max_active}) reached. Pause or cancel another routine first."
                )));
            }
        }
        task.paused = false;
        task.consecutive_failures = 0;
        if let Some(next_ts) = next {
            task.next_run_at = next_ts;
        }
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine resumed");

        if let Some(page) = detail_page {
            let draft = render_detail(
                ctx,
                i.user.id,
                i.guild_id,
                &self.in_flight,
                &task,
                page,
                Some(&format!("▶️ Routine #{id} resumed.")),
                false,
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        } else if is_ephemeral_list(i) {
            let draft = render_list(
                ctx,
                i.user.id,
                i.guild_id,
                &self.in_flight,
                0,
                Some(&format!("▶️ Routine #{id} resumed.")),
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        } else {
            let updated =
                ui::with_status_line(&i.message.content, &format!("▶️ Routine #{id} resumed."));
            let draft = Draft::new()
                .content(updated)
                .components(vec![ui::notification_buttons(id)])
                .allowed_mentions(no_pings());
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        }
        Ok(())
    }

    async fn cancel_button(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        return_page: Option<usize>,
    ) -> Result<()> {
        let _task =
            load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Control).await?;
        ctx.db
            .call(move |conn| Ok(store::delete(conn, id)?))
            .await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine cancelled");

        if let Some(page) = return_page {
            let draft = render_list(
                ctx,
                i.user.id,
                i.guild_id,
                &self.in_flight,
                page,
                Some(&format!("🗑 Routine #{id} cancelled.")),
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        } else if is_ephemeral_list(i) {
            let draft = render_list(
                ctx,
                i.user.id,
                i.guild_id,
                &self.in_flight,
                0,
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

    async fn confirm_channel_cancel(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
    ) -> Result<()> {
        let _task =
            load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Control).await?;
        ctx.db
            .call(move |conn| Ok(store::delete(conn, id)?))
            .await?;
        self.wake.notify_one();
        info!(routine = id, user = %i.user.id, "routine cancelled from channel confirmation");
        let draft = Draft::new()
            .v2()
            .ephemeral()
            .components(vec![crate::util::discord::v2_container(
                Some(crate::util::discord::VIVY_TEAL),
                vec![crate::util::discord::v2_text(format!(
                    "🗑️ Routine **#{id}** cancelled."
                ))],
            )])
            .allowed_mentions(no_pings());
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn submit_create_modal(&self, ctx: &BotCtx, m: &ModalInteraction) -> Result<()> {
        let when_raw = modal_field(m, "when").trim();
        let prompt_raw = modal_field(m, "prompt").trim();
        let watch_raw = modal_field(m, "watch_url").trim();
        let max_runs_raw = modal_field(m, "max_runs").trim();
        let quiet_raw = modal_field(m, "quiet").trim();

        if prompt_raw.is_empty() {
            return Err(user_error("Prompt cannot be empty."));
        }
        if prompt_raw.chars().count() > tools::MAX_PROMPT_CHARS {
            return Err(user_error(format!(
                "Prompt is too long (max {} characters).",
                tools::MAX_PROMPT_CHARS
            )));
        }
        if when_raw.is_empty() {
            return Err(user_error("Schedule (`when`) cannot be empty."));
        }
        let max_runs = if max_runs_raw.is_empty() {
            None
        } else {
            let parsed: i64 = max_runs_raw
                .parse()
                .map_err(|_| user_error("Max runs must be 0 (unlimited) or a positive integer."))?;
            if parsed < 0 || parsed > i64::from(u32::MAX) {
                return Err(user_error(
                    "Max runs must be 0 (unlimited) or a positive integer.",
                ));
            }
            (parsed > 0).then_some(parsed as u32)
        };
        let only_if_triggered = parse_quiet_flag(quiet_raw)?.unwrap_or(false);
        if !watch_raw.is_empty() {
            watch::validate_watch_url(watch_raw).map_err(user_error)?;
        }

        let user_zone = user_settings::timezone(&ctx.db, m.user.id).await?;
        let home = user_zone.unwrap_or(Tz::UTC);
        let cfg = settings(ctx);
        let parsed = tools::parse_schedule(when_raw, Utc::now(), home, cfg.min_interval_minutes)?;

        m.defer(ctx).await?;

        let (watch_url, watch_etag, watch_last_modified, watch_hash, watch_snippet) =
            if watch_raw.is_empty() {
                (None, None, None, None, None)
            } else {
                match watch::check_url(watch_raw, None, None, None, watch::SEED_TIMEOUT).await {
                    Ok(WatchCheck::Changed(snap)) => (
                        Some(watch_raw.to_string()),
                        snap.etag,
                        snap.last_modified,
                        Some(snap.hash),
                        Some(snap.snippet),
                    ),
                    Ok(WatchCheck::Unchanged { .. }) | Err(_) => {
                        (Some(watch_raw.to_string()), None, None, None, None)
                    }
                }
            };

        let max_active = cfg.max_active_per_user;
        let max_total = max_active.saturating_mul(2).max(10);
        let new = store::NewTask {
            guild_id: m.guild_id.map(|g| g.get()),
            channel_id: m.channel_id.get(),
            user_id: m.user.id.get(),
            prompt: prompt_raw.to_string(),
            only_if_triggered,
            schedule_text: parsed.schedule_text,
            repeat_rule: parsed.repeat_rule,
            tz: home.name().to_string(),
            next_run_at: parsed.next_run_at,
            max_runs,
            created_at: Utc::now().timestamp(),
            watch_url,
            watch_etag,
            watch_last_modified,
            watch_hash,
            watch_snippet,
        };
        let note = match ctx
            .db
            .call(move |conn| {
                Ok(store::add_if_under_limit(
                    conn, &new, max_active, max_total,
                )?)
            })
            .await?
        {
            store::AddOutcome::Added(id) => {
                self.wake.notify_one();
                info!(routine = id, user = %m.user.id, "routine created via modal");
                format!(
                    "✅ Routine **#{id}** scheduled — next run <t:{}:R> (<t:{}:f>).",
                    parsed.next_run_at, parsed.next_run_at
                )
            }
            store::AddOutcome::ActiveLimitReached(active) => format!(
                "⚠️ You already have {active} active routines (limit: {max_active}). Pause or cancel one first."
            ),
            store::AddOutcome::TotalLimitReached(total) => format!(
                "⚠️ You already have {total} routines including paused ones (limit: {max_total}). Cancel one first."
            ),
        };
        let draft =
            render_list(ctx, m.user.id, m.guild_id, &self.in_flight, 0, Some(&note)).await?;
        m.edit_response(ctx, draft).await?;
        Ok(())
    }

    async fn open_edit_modal(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        page: usize,
    ) -> Result<()> {
        let task = load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Edit).await?;
        if scheduler::snapshot(&self.in_flight).contains(&id) {
            return Err(user_error(format!(
                "Routine #{id} is currently running. Wait for it to finish before editing it."
            )));
        }
        let zone = user_settings::timezone(&ctx.db, i.user.id)
            .await?
            .unwrap_or(Tz::UTC);
        let modal = ui::edit_modal(&task, page, zone);
        i.create_response(ctx, Response::Modal(modal)).await?;
        Ok(())
    }

    async fn submit_edit_modal(
        &self,
        ctx: &BotCtx,
        m: &ModalInteraction,
        id: i64,
        page: usize,
    ) -> Result<()> {
        let task = load_managed_task(ctx, m.user.id, m.guild_id, id, ManageAction::Edit).await?;
        let Some(_guard) = InFlightGuard::acquire(&self.in_flight, id) else {
            return Err(user_error(format!(
                "Routine #{id} is currently running. Wait for it to finish before editing it."
            )));
        };

        let when_raw = modal_field(m, "when").trim();
        let prompt_raw = modal_field(m, "prompt").trim();
        let watch_raw = modal_field(m, "watch_url").trim();
        let max_runs_raw = modal_field(m, "max_runs").trim();
        let quiet_raw = modal_field(m, "quiet").trim();
        let only_if_triggered = parse_quiet_flag(quiet_raw)?;

        if prompt_raw.is_empty() {
            return Err(user_error("Prompt cannot be empty."));
        }
        if prompt_raw.chars().count() > tools::MAX_PROMPT_CHARS {
            return Err(user_error(format!(
                "Prompt is too long (max {} characters).",
                tools::MAX_PROMPT_CHARS
            )));
        }
        if when_raw.is_empty() {
            return Err(user_error("Schedule (`when`) cannot be empty."));
        }

        let user_zone = user_settings::timezone(&ctx.db, m.user.id).await?;
        let home = user_zone.unwrap_or(Tz::UTC);
        let cfg = settings(ctx);

        let previous_when = ui::editable_when(&task, home);
        let schedule = if when_raw == previous_when.trim() {
            None
        } else {
            let parsed =
                tools::parse_schedule(when_raw, Utc::now(), home, cfg.min_interval_minutes)?;
            Some(SchedulePatch {
                schedule_text: parsed.schedule_text,
                repeat_rule: parsed.repeat_rule,
                tz: home.name().to_string(),
                next_run_at: parsed.next_run_at,
            })
        };

        let max_runs = if max_runs_raw.is_empty() {
            if task.max_runs.is_some() {
                Some(None)
            } else {
                None
            }
        } else {
            let parsed_max: i64 = max_runs_raw
                .parse()
                .map_err(|_| user_error("Max runs must be 0 (unlimited) or a positive integer."))?;
            if parsed_max < 0 || parsed_max > i64::from(u32::MAX) {
                return Err(user_error(
                    "Max runs must be 0 (unlimited) or a positive integer.",
                ));
            }
            let next_max = (parsed_max > 0).then_some(parsed_max as u32);
            if let Some(max) = next_max
                && max <= task.run_count
            {
                return Err(user_error(format!(
                    "Max runs ({max}) must be greater than the routine's current run count ({}).",
                    task.run_count
                )));
            }
            Some(next_max)
        };

        let needs_watch_seed =
            !watch_raw.is_empty() && task.watch_url.as_deref() != Some(watch_raw);
        if needs_watch_seed {
            watch::validate_watch_url(watch_raw).map_err(user_error)?;
        }

        // Defer before any network seed call so Discord's 3-second interaction window never expires.
        m.defer(ctx).await?;

        let watch_patch = if watch_raw.is_empty() {
            if task.watch_url.is_some() {
                WatchPatch::Clear
            } else {
                WatchPatch::Unchanged
            }
        } else if !needs_watch_seed {
            WatchPatch::Unchanged
        } else {
            match watch::check_url(watch_raw, None, None, None, watch::SEED_TIMEOUT).await {
                Ok(WatchCheck::Changed(snap)) => WatchPatch::Set {
                    url: watch_raw.to_string(),
                    etag: snap.etag,
                    last_modified: snap.last_modified,
                    hash: Some(snap.hash),
                    snippet: Some(snap.snippet),
                },
                Ok(WatchCheck::Unchanged { .. }) | Err(_) => WatchPatch::Set {
                    url: watch_raw.to_string(),
                    etag: None,
                    last_modified: None,
                    hash: None,
                    snippet: None,
                },
            }
        };

        let patch = TaskPatch {
            prompt: Some(prompt_raw.to_string()),
            only_if_triggered,
            schedule,
            max_runs,
            watch: watch_patch,
        };
        let outcome = ctx
            .db
            .call(move |conn| Ok(store::apply_patch(conn, id, &patch)?))
            .await?;

        let draft =
            match outcome {
                PatchOutcome::Updated(updated) => {
                    self.wake.notify_one();
                    info!(routine = id, user = %m.user.id, "routine edited via modal");
                    render_detail(
                        ctx,
                        m.user.id,
                        m.guild_id,
                        &self.in_flight,
                        &updated,
                        page,
                        Some(&format!("✏️ Routine #{id} updated.")),
                        false,
                    )
                    .await?
                }
                PatchOutcome::NotFound => {
                    render_list(
                        ctx,
                        m.user.id,
                        m.guild_id,
                        &self.in_flight,
                        page,
                        Some(&format!(
                            "⚠️ Routine #{id} has already finished or been cancelled."
                        )),
                    )
                    .await?
                }
                PatchOutcome::MaxRunsTooLow { max, run_count } => render_detail(
                    ctx,
                    m.user.id,
                    m.guild_id,
                    &self.in_flight,
                    &task,
                    page,
                    Some(&format!(
                        "⚠️ Max runs ({max}) must be greater than current run count ({run_count})."
                    )),
                    false,
                )
                .await?,
            };
        m.edit_response(ctx, draft).await?;
        Ok(())
    }

    async fn run_button(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        detail_page: Option<usize>,
    ) -> Result<()> {
        let task = load_managed_task(ctx, i.user.id, i.guild_id, id, ManageAction::Trigger).await?;
        if ctx.ai.chat().is_none() {
            return Err(user_error("No AI model is configured right now."));
        }

        let in_ephemeral_view = detail_page.is_some() || is_ephemeral_list(i);
        // Acquire the per-task guard before responding so the initial UI update immediately
        // reflects the running state and prevents concurrent double-clicks.
        let Some(guard) = InFlightGuard::acquire(&self.in_flight, id) else {
            let note = format!("⏳ Routine #{id} is already running right now.");
            if !in_ephemeral_view {
                i.create_response(
                    ctx,
                    Response::Message(Draft::new().content(note).ephemeral()),
                )
                .await?;
                return Ok(());
            }
            let draft = match detail_page {
                Some(page) => {
                    render_detail(
                        ctx,
                        i.user.id,
                        i.guild_id,
                        &self.in_flight,
                        &task,
                        page,
                        Some(&note),
                        false,
                    )
                    .await?
                }
                None => {
                    render_list(ctx, i.user.id, i.guild_id, &self.in_flight, 0, Some(&note)).await?
                }
            };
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
        if in_ephemeral_view {
            let initial_draft = match detail_page {
                Some(page) => {
                    render_detail(
                        ctx,
                        i.user.id,
                        i.guild_id,
                        &self.in_flight,
                        &task,
                        page,
                        Some(&initial_note),
                        false,
                    )
                    .await?
                }
                None => {
                    render_list(
                        ctx,
                        i.user.id,
                        i.guild_id,
                        &self.in_flight,
                        0,
                        Some(&initial_note),
                    )
                    .await?
                }
            };
            i.create_response(ctx, Response::UpdateMessage(initial_draft))
                .await?;
        } else {
            i.create_response(
                ctx,
                Response::Message(Draft::new().content(initial_note.clone()).ephemeral()),
            )
            .await?;
        }

        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let progress_task = if in_ephemeral_view {
            Some(tokio::spawn(forward_progress(
                ctx.clone(),
                i.clone(),
                self.in_flight.clone(),
                id,
                detail_page,
                started_unix,
                initial_note,
                progress_rx,
            )))
        } else {
            drop(progress_rx);
            None
        };

        let result = scheduler::run_now(ctx, task, &self.in_flight, guard, Some(progress_tx)).await;
        // `progress_tx` was moved into `run_now` and is now dropped; wait for the updater
        // task to exit so a late progress edit can never overwrite the final result.
        if let Some(handle) = progress_task {
            let _ = handle.await;
        }

        let elapsed = ui::format_duration(started_instant.elapsed());
        let note = format_run_result(id, &elapsed, result);
        self.wake.notify_one();

        let draft = if !in_ephemeral_view {
            Draft::new().content(note).ephemeral()
        } else if let Some(page) = detail_page {
            let fresh = ctx.db.read(move |conn| Ok(store::get(conn, id)?)).await?;
            match fresh {
                Some(updated_task) => {
                    render_detail(
                        ctx,
                        i.user.id,
                        i.guild_id,
                        &self.in_flight,
                        &updated_task,
                        page,
                        Some(&note),
                        false,
                    )
                    .await?
                }
                None => {
                    render_list(
                        ctx,
                        i.user.id,
                        i.guild_id,
                        &self.in_flight,
                        page,
                        Some(&note),
                    )
                    .await?
                }
            }
        } else {
            render_list(ctx, i.user.id, i.guild_id, &self.in_flight, 0, Some(&note)).await?
        };
        if let Err(err) = i.edit_response(ctx, draft).await {
            debug!(routine = id, "final routine view edit failed: {err:#}");
        }
        Ok(())
    }
}

fn modal_field<'a>(m: &'a ModalInteraction, custom_id: &str) -> &'a str {
    m.inputs
        .iter()
        .find(|(k, _)| k == custom_id)
        .map(|(_, v)| v.as_str())
        .unwrap_or_default()
}

fn parse_quiet_flag(raw: &str) -> Result<Option<bool>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "yes" | "y" | "true" | "1" | "on" | "quiet" => Ok(Some(true)),
        "no" | "n" | "false" | "0" | "off" | "always" => Ok(Some(false)),
        _ => Err(user_error(
            "Quiet watcher must be `yes` or `no` (or leave blank to keep current setting).",
        )),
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
#[allow(clippy::too_many_arguments)]
async fn forward_progress(
    ctx: BotCtx,
    i: ComponentInteraction,
    in_flight: InFlight,
    id: i64,
    detail_page: Option<usize>,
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

        let draft_res = if let Some(page) = detail_page {
            match ctx.db.read(move |conn| Ok(store::get(conn, id)?)).await {
                Ok(Some(task)) => {
                    render_detail(
                        &ctx,
                        i.user.id,
                        i.guild_id,
                        &in_flight,
                        &task,
                        page,
                        Some(&note),
                        false,
                    )
                    .await
                }
                Ok(None) => {
                    render_list(&ctx, i.user.id, i.guild_id, &in_flight, page, Some(&note)).await
                }
                Err(err) => Err(err),
            }
        } else {
            render_list(&ctx, i.user.id, i.guild_id, &in_flight, 0, Some(&note)).await
        };

        match draft_res {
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
    /// Inspect, pause, or cancel: creator, or a bot admin/owner in a server.
    Control,
    /// Manual run or resume: creator, or a bot admin/owner in a server (owner-authored
    /// routines require a bot owner).
    Trigger,
    /// Edit prompt/schedule/watcher: creator, or a bot owner in a server.
    Edit,
}

/// Loads routine `id` and enforces guild/DM scope match and action-appropriate authorization.
async fn load_managed_task(
    ctx: &BotCtx,
    caller: UserId,
    guild_id: Option<GuildId>,
    id: i64,
    action: ManageAction,
) -> Result<store::RoutineTask> {
    let task = ctx
        .db
        .read(move |conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or_else(|| user_error("That routine has already finished or been cancelled."))?;
    if task.guild_id != guild_id.map(|g| g.get())
        || (task.guild_id.is_none() && task.user_id != caller.get())
    {
        return Err(user_error(
            "That routine has already finished or been cancelled.",
        ));
    }
    let is_admin = ctx.can_admin(caller);
    let is_owner = ctx.is_owner(caller);
    let author_is_owner = ctx.is_owner(UserId::new(task.user_id));
    let allowed = match action {
        ManageAction::Control => store::can_manage(&task, caller.get(), is_admin || is_owner),
        ManageAction::Trigger => {
            store::can_trigger(&task, caller.get(), is_admin, is_owner, author_is_owner)
        }
        ManageAction::Edit => store::can_edit(&task, caller.get(), is_owner),
    };
    if !allowed {
        let msg = match action {
            ManageAction::Edit => format!(
                "Only <@{}> (or the bot owner) can edit routine #{id}.",
                task.user_id
            ),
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
    user: UserId,
    guild_id: Option<GuildId>,
    in_flight: &InFlight,
    page: usize,
    note: Option<&str>,
) -> Result<Draft> {
    let guild = guild_id.map(|g| g.get());
    let is_admin = ctx.is_admin(user) || ctx.is_owner(user);
    let show_owners = is_admin && guild.is_some();
    let tasks = ctx
        .db
        .read(move |conn| {
            if let Some(guild_id) = guild
                && is_admin
            {
                Ok(store::list_for_guild(conn, guild_id)?)
            } else {
                Ok(store::list_for_user(conn, user.get(), guild)?)
            }
        })
        .await?;
    let user_zone = user_settings::timezone(&ctx.db, user).await?;
    let tz_unset = user_zone.is_none();
    let zone = user_zone.unwrap_or(Tz::UTC);
    let running = scheduler::snapshot(in_flight);
    Ok(ui::list_draft(
        &tasks,
        page,
        note,
        zone,
        tz_unset,
        show_owners,
        &running,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn render_detail(
    ctx: &BotCtx,
    user: UserId,
    guild_id: Option<GuildId>,
    in_flight: &InFlight,
    task: &store::RoutineTask,
    page: usize,
    note: Option<&str>,
    confirm_cancel: bool,
) -> Result<Draft> {
    let task_id = task.id;
    let runs = ctx
        .db
        .read(move |conn| Ok(store::recent_runs(conn, task_id, 3)?))
        .await?;
    let user_zone = user_settings::timezone(&ctx.db, user).await?;
    let tz_unset = user_zone.is_none();
    let zone = user_zone.unwrap_or(Tz::UTC);
    let is_running = scheduler::snapshot(in_flight).contains(&task_id);
    let is_admin = ctx.can_admin(user);
    let is_owner = ctx.is_owner(user);
    let show_owner = (is_admin || is_owner) && guild_id.is_some();
    let can_edit = store::can_edit(task, user.get(), is_owner);
    let can_trigger = store::can_trigger(
        task,
        user.get(),
        is_admin,
        is_owner,
        ctx.is_owner(UserId::new(task.user_id)),
    );
    Ok(ui::detail_draft(
        task,
        &runs,
        page,
        note,
        zone,
        tz_unset,
        show_owner,
        is_running,
        can_edit,
        can_trigger,
        confirm_cancel,
    ))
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
