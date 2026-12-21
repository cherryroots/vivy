//! Chat tool for routines: unified `routines` tool (`schedule`, `edit`, `list`,
//! `pause`, `resume`, `cancel`), with legacy tool names kept as internal aliases.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};

use super::scheduler::{self, InFlight, InFlightGuard};
use super::settings;
use super::store::{self, NewTask, PatchOutcome, SchedulePatch, TaskPatch, WatchPatch};
use super::watch::{self, WatchCheck};
use crate::ai::ToolDef;
use crate::core::{Asker, BotCtx, Result, settings as user_settings, user_error};
use crate::util::discord::UserId;
use crate::util::schedule::{self, Repeat, When};
use crate::util::shorten;

/// Maximum prompt length for a scheduled routine (matches Discord's 4,000-char modal TextInput cap).
pub(super) const MAX_PROMPT_CHARS: usize = 4000;

/// Prompt length above which multi-routine `list` output truncates and hints to pass `id`.
const LIST_PROMPT_PREVIEW_CHARS: usize = 300;

/// Maximum total (active + paused) routines one user may store: `max_active_per_user * 2`,
/// with a floor of `10` so paused routines cannot be created without bound.
pub fn max_total_per_user(max_active_per_user: usize) -> usize {
    max_active_per_user.saturating_mul(2).max(10)
}

pub fn defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "routines",
        description: "Schedules or manages proactive background tasks where Vivy wakes up later (once or repeating), researches, runs sandbox scripts, refreshes published pages, or delegates to Antigravity, and posts updates in this channel. Use for periodic watching/monitoring/refreshing (not plain reminders). Actions: `schedule` (needs `when`, `prompt`), `edit` (in place; needs `id` + ≥1 field; creator or bot owner only), `list` (active & paused routines; optional `id` shows one routine's full prompt), `pause` (`id`), `resume` (`id`), `cancel` (`id`).",
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["schedule", "edit", "list", "pause", "resume", "cancel"],
                    "description": "Operation to perform."
                },
                "id": {
                    "type": "integer",
                    "description": "Routine ID from `action: \"list\"` (required for edit/pause/resume/cancel; optional on list to inspect one routine's full prompt)."
                },
                "when": {
                    "type": "string",
                    "description": "Schedule in English: \"in 2h\", \"tomorrow at 9am\", \"every 30 minutes\", \"every 2 hours\", \"every day at 9:00\", \"every weekday at 8:30\", \"every monday at 10:00\", \"weekly\", \"monthly\", \"every month on the 1st at 9:00\". Zone-less times use the asker's timezone."
                },
                "prompt": {
                    "type": "string",
                    "description": "What Vivy should check, research, or do when the routine fires (max 4000 chars)."
                },
                "only_if_triggered": {
                    "type": "boolean",
                    "description": "Quiet watcher mode: stay silent unless something noteworthy or new is found. Defaults to true when `watch_url` is set, else false."
                },
                "watch_url": {
                    "type": "string",
                    "description": "Public http(s) URL (RSS/Atom, GitHub releases, changelog, webpage) pre-checked via ETag/content hash before waking the AI ($0 when unchanged). Pass \"\" on edit to clear."
                },
                "max_runs": {
                    "type": "integer",
                    "description": "Stop automatically after this many runs (positive integer; pass 0 on edit to clear)."
                }
            },
            "required": ["action"],
        }),
    }]
}

/// Parsed and validated schedule ready to save.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSchedule {
    pub next_run_at: i64,
    pub repeat_rule: Option<String>,
    pub schedule_text: String,
    pub uses_home_zone: bool,
}

/// Parses `when` in `home` timezone and enforces `min_interval_minutes` for recurring rules.
pub fn parse_schedule(
    when: &str,
    now: DateTime<Utc>,
    home: Tz,
    min_interval_minutes: u64,
) -> Result<ParsedSchedule> {
    let trimmed = when.trim();
    if trimmed.is_empty() {
        return Err(user_error("`when` is empty."));
    }
    let parsed = schedule::parse_when_with_minutes(trimmed).map_err(user_error)?;
    if let When::Every(repeat) = &parsed {
        schedule::check_min_interval(repeat, min_interval_minutes).map_err(user_error)?;
    }
    let next_run_at = schedule::resolve(&parsed, now, home)
        .map_err(user_error)?
        .timestamp();
    let repeat_rule = match &parsed {
        When::Every(repeat) => Some(schedule::describe_repeat(repeat, home)),
        _ => None,
    };
    let schedule_text = match &repeat_rule {
        Some(rule) => schedule::repeat_for_display(rule, home),
        None => trimmed.to_string(),
    };
    let uses_home_zone = matches!(
        parsed,
        When::At { zone: None, .. } | When::Every(Repeat { zone: None, .. })
    );
    Ok(ParsedSchedule {
        next_run_at,
        repeat_rule,
        schedule_text,
        uses_home_zone,
    })
}

/// Runs a routine chat tool. Returns `(changed, text)` where `changed` wakes the scheduler.
pub async fn run(
    ctx: &BotCtx,
    asker: &Asker,
    in_flight: &InFlight,
    name: &str,
    args: &Value,
) -> Result<(bool, String)> {
    let zone = user_settings::timezone(&ctx.db, asker.user).await?;
    let home = zone.unwrap_or(Tz::UTC);
    let user = asker.user.get();
    let cfg = settings(ctx);

    let action = match name {
        "routines" => args["action"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                user_error(
                    "`action` is required (one of: schedule, edit, list, pause, resume, cancel).",
                )
            })?,
        "schedule_routine" => "schedule",
        "edit_routine" => "edit",
        "list_routines" => "list",
        "cancel_routine" => "cancel",
        "pause_routine" => "pause",
        "resume_routine" => "resume",
        _ => return Err(user_error(format!("routines has no tool named {name}"))),
    };

    match action {
        "schedule" => {
            let when = args["when"].as_str().unwrap_or_default();
            let prompt = args["prompt"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            if prompt.is_empty() {
                return Err(user_error("`prompt` is empty."));
            }
            if prompt.chars().count() > MAX_PROMPT_CHARS {
                return Err(user_error(format!(
                    "`prompt` is too long (max {MAX_PROMPT_CHARS} characters)."
                )));
            }
            let watch_url = match args.get("watch_url").and_then(Value::as_str).map(str::trim) {
                Some(raw) if !raw.is_empty() => {
                    watch::validate_watch_url(raw).map_err(user_error)?;
                    Some(raw.to_string())
                }
                _ => None,
            };
            let only_if_triggered = args["only_if_triggered"]
                .as_bool()
                .unwrap_or(watch_url.is_some());
            let max_runs = parse_max_runs(args)?;
            let parsed = parse_schedule(when, Utc::now(), home, cfg.min_interval_minutes)?;

            let max_active = cfg.max_active_per_user;
            let max_total = max_total_per_user(max_active);
            // Quick pre-check before any external HTTP `seed_watch` call; re-checked atomically
            // inside `add_if_under_limit` below.
            let (active, total) = ctx
                .db
                .call(move |conn| {
                    Ok((
                        store::count_active_for_user(conn, user)?,
                        store::count_total_for_user(conn, user)?,
                    ))
                })
                .await?;
            if active >= max_active {
                return Err(user_error(format!(
                    "The asker already has {active} active routines (limit: {max_active}). Pause or cancel one first in /dashboard."
                )));
            }
            if total >= max_total {
                return Err(user_error(format!(
                    "The asker already has {total} routines including paused ones (limit: {max_total}). Cancel one first in /dashboard."
                )));
            }

            // Best-effort initial baseline probe for zero-cost watchers so the first scheduled
            // poll already knows what is currently live.
            let seed = match watch_url.as_deref() {
                Some(url) => seed_watch(url).await,
                None => SeedResult::default(),
            };

            let new = NewTask {
                guild_id: asker.guild.map(|g| g.get()),
                channel_id: asker.channel.get(),
                user_id: user,
                prompt,
                only_if_triggered,
                schedule_text: parsed.schedule_text.clone(),
                repeat_rule: parsed.repeat_rule.clone(),
                tz: home.name().to_string(),
                next_run_at: parsed.next_run_at,
                max_runs,
                created_at: Utc::now().timestamp(),
                watch_url,
                watch_etag: seed.etag,
                watch_last_modified: seed.last_modified,
                watch_hash: seed.hash,
                watch_snippet: seed.snippet,
            };
            let id = match ctx
                .db
                .call(move |conn| {
                    Ok(store::add_if_under_limit(
                        conn, &new, max_active, max_total,
                    )?)
                })
                .await?
            {
                store::AddOutcome::Added(id) => id,
                store::AddOutcome::ActiveLimitReached(active) => {
                    return Err(user_error(format!(
                        "The asker already has {active} active routines (limit: {max_active}). Pause or cancel one first in /dashboard."
                    )));
                }
                store::AddOutcome::TotalLimitReached(total) => {
                    return Err(user_error(format!(
                        "The asker already has {total} routines including paused ones (limit: {max_total}). Cancel one first in /dashboard."
                    )));
                }
            };

            let mut text = format!(
                "Routine #{id} scheduled for {}. In Discord, <t:{}:f> shows that time to each reader.",
                local(parsed.next_run_at, home),
                parsed.next_run_at,
            );
            if let Some(rule) = &parsed.repeat_rule {
                text.push_str(&format!(
                    " Repeats {}.",
                    schedule::repeat_for_display(rule, home)
                ));
            }
            if let Some(note) = seed.note {
                text.push_str(&note);
            } else if only_if_triggered {
                text.push_str(
                    " Quiet watcher mode: will only post if something noteworthy or new is found.",
                );
            }
            if let Some(max) = max_runs {
                text.push_str(&format!(" Will stop after {max} runs."));
            }
            if zone.is_none() && parsed.uses_home_zone {
                text.push_str(" The asker has no timezone set, so times were read as UTC; they can set one with /timezone.");
            }
            Ok((true, text))
        }
        "edit" => {
            let id = id_arg(args)?;
            let task = load_managed_task(ctx, asker, id, "edit", ManageAction::Edit).await?;

            // Hold the per-task in-flight guard across validation, optional watch seeding, and
            // the atomic SQLite patch so an edit cannot race with a scheduled or manual run.
            let _guard = acquire_edit_guard(in_flight, id)?;

            let has_when = has_arg(args, "when");
            let has_prompt = has_arg(args, "prompt");
            let has_quiet = has_arg(args, "only_if_triggered");
            let has_watch = has_arg(args, "watch_url");
            let has_max_runs = has_arg(args, "max_runs");
            if !(has_when || has_prompt || has_quiet || has_watch || has_max_runs) {
                return Err(user_error(
                    "Specify at least one field to update (`when`, `prompt`, `only_if_triggered`, `watch_url`, or `max_runs`).",
                ));
            }

            let prompt = if has_prompt {
                let raw = args["prompt"]
                    .as_str()
                    .ok_or_else(|| user_error("`prompt` must be a string."))?
                    .trim()
                    .to_string();
                if raw.is_empty() {
                    return Err(user_error("`prompt` is empty."));
                }
                if raw.chars().count() > MAX_PROMPT_CHARS {
                    return Err(user_error(format!(
                        "`prompt` is too long (max {MAX_PROMPT_CHARS} characters)."
                    )));
                }
                Some(raw)
            } else {
                None
            };

            let (schedule, uses_home_zone) = if has_when {
                let when = args["when"]
                    .as_str()
                    .ok_or_else(|| user_error("`when` must be a string."))?;
                let parsed = parse_schedule(when, Utc::now(), home, cfg.min_interval_minutes)?;
                (
                    Some(SchedulePatch {
                        schedule_text: parsed.schedule_text,
                        repeat_rule: parsed.repeat_rule,
                        tz: home.name().to_string(),
                        next_run_at: parsed.next_run_at,
                    }),
                    parsed.uses_home_zone,
                )
            } else {
                (None, false)
            };

            let only_if_triggered = if has_quiet {
                Some(
                    args["only_if_triggered"]
                        .as_bool()
                        .ok_or_else(|| user_error("`only_if_triggered` must be a boolean."))?,
                )
            } else {
                None
            };

            let max_runs = if has_max_runs {
                let next_max = parse_edit_max_runs(args)?;
                if let Some(max) = next_max
                    && max <= task.run_count
                {
                    return Err(user_error(format!(
                        "`max_runs` ({max}) must be greater than the routine's current run count ({}).",
                        task.run_count
                    )));
                }
                Some(next_max)
            } else {
                None
            };

            let (watch, seed_note) = if has_watch {
                let raw = args["watch_url"]
                    .as_str()
                    .ok_or_else(|| user_error("`watch_url` must be a string."))?
                    .trim();
                if raw.is_empty() {
                    (WatchPatch::Clear, None)
                } else if task.watch_url.as_deref() == Some(raw) {
                    (WatchPatch::Unchanged, None)
                } else {
                    watch::validate_watch_url(raw).map_err(user_error)?;
                    let seed = seed_watch(raw).await;
                    (
                        WatchPatch::Set {
                            url: raw.to_string(),
                            etag: seed.etag,
                            last_modified: seed.last_modified,
                            hash: seed.hash,
                            snippet: seed.snippet,
                        },
                        seed.note,
                    )
                }
            } else {
                (WatchPatch::Unchanged, None)
            };

            let patch = TaskPatch {
                prompt,
                only_if_triggered,
                schedule,
                max_runs,
                watch,
            };
            let outcome = ctx
                .db
                .call(move |conn| Ok(store::apply_patch(conn, id, &patch)?))
                .await?;
            let updated = match outcome {
                PatchOutcome::Updated(task) => *task,
                PatchOutcome::NotFound => {
                    return Err(user_error(format!("There is no routine #{id}.")));
                }
                PatchOutcome::MaxRunsTooLow { max, run_count } => {
                    return Err(user_error(format!(
                        "`max_runs` ({max}) must be greater than the routine's current run count ({run_count})."
                    )));
                }
            };

            let mut text = format!(
                "Routine #{id} updated. Next run: {} (<t:{}:f>).",
                local(updated.next_run_at, home),
                updated.next_run_at,
            );
            if let Some(rule) = &updated.repeat_rule {
                text.push_str(&format!(
                    " Repeats {}.",
                    schedule::repeat_for_display(rule, home)
                ));
            }
            if let Some(note) = seed_note {
                text.push_str(&note);
            } else if updated.only_if_triggered {
                text.push_str(" Quiet watcher mode enabled.");
            }
            if let Some(max) = updated.max_runs {
                text.push_str(&format!(" Will stop after {max} runs."));
            }
            if updated.paused {
                text.push_str(" Note: this routine is currently paused.");
            }
            if zone.is_none() && uses_home_zone {
                text.push_str(" The asker has no timezone set, so times were read as UTC; they can set one with /timezone.");
            }
            Ok((true, text))
        }
        "list" => {
            let is_admin = ctx.can_admin(asker.user);
            let guild = asker.guild.map(|g| g.get());
            let show_all_in_guild = is_admin && guild.is_some();
            let filter_id = if has_arg(args, "id") {
                Some(id_arg(args)?)
            } else {
                None
            };
            let list = ctx
                .db
                .read(move |conn| {
                    if let Some(guild_id) = guild
                        && is_admin
                    {
                        Ok(store::list_for_guild(conn, guild_id)?)
                    } else {
                        Ok(store::list_for_user(conn, user, guild)?)
                    }
                })
                .await?;
            if let Some(target_id) = filter_id {
                let Some(task) = list.iter().find(|t| t.id == target_id) else {
                    return Err(user_error(format!("There is no routine #{target_id}.")));
                };
                return Ok((
                    false,
                    format_routine_line(task, home, show_all_in_guild, false),
                ));
            }
            if list.is_empty() {
                return Ok((false, "No scheduled routines.".to_string()));
            }
            let truncate = list.len() > 1;
            let lines: Vec<String> = list
                .iter()
                .map(|t| format_routine_line(t, home, show_all_in_guild, truncate))
                .collect();
            Ok((false, lines.join("\n")))
        }
        "cancel" => {
            let id = id_arg(args)?;
            let _task = load_managed_task(ctx, asker, id, "cancel", ManageAction::Control).await?;
            ctx.db
                .call(move |conn| Ok(store::delete(conn, id)?))
                .await?;
            Ok((true, format!("Routine #{id} cancelled.")))
        }
        "pause" => {
            let id = id_arg(args)?;
            let task = load_managed_task(ctx, asker, id, "pause", ManageAction::Control).await?;
            if task.paused {
                return Ok((false, format!("Routine #{id} is already paused.")));
            }
            ctx.db.call(move |conn| Ok(store::pause(conn, id)?)).await?;
            Ok((
                true,
                format!(
                    "Routine #{id} paused. You can resume it anytime in chat or in /dashboard."
                ),
            ))
        }
        "resume" => {
            let id = id_arg(args)?;
            let task = load_managed_task(ctx, asker, id, "resume", ManageAction::Trigger).await?;
            if !task.paused {
                return Ok((false, format!("Routine #{id} is already active.")));
            }
            let owner = task.user_id;
            let max_active = cfg.max_active_per_user;
            let next = scheduler::next_run_on_resume(&task, Utc::now().timestamp());
            let effective_next = next.unwrap_or(task.next_run_at);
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
                    return Ok((false, format!("Routine #{id} is already active.")));
                }
                store::ResumeOutcome::ActiveLimitReached(_) => {
                    return Err(user_error(format!(
                        "Cannot resume routine #{id}: active routine limit ({max_active}) reached. Pause or cancel another routine first."
                    )));
                }
            }
            Ok((
                true,
                format!(
                    "Routine #{id} resumed. Next run: {} (<t:{effective_next}:f>).",
                    local(effective_next, home)
                ),
            ))
        }
        other => Err(user_error(format!(
            "Unknown routines action {other:?} (use schedule, edit, list, pause, resume, or cancel)."
        ))),
    }
}

fn format_routine_line(
    t: &store::RoutineTask,
    home: Tz,
    show_all_in_guild: bool,
    truncate: bool,
) -> String {
    let status = if t.paused { "paused" } else { "active" };
    let repeat = match &t.repeat_rule {
        Some(r) => format!("repeats {}", schedule::repeat_for_display(r, home)),
        None => "one-off".to_string(),
    };
    let mode = match (&t.watch_url, t.only_if_triggered) {
        (Some(url), true) => format!(", watches {url}, quiet watcher"),
        (Some(url), false) => format!(", watches {url}"),
        (None, true) => ", quiet watcher".to_string(),
        (None, false) => String::new(),
    };
    let runs = match t.max_runs {
        Some(max) => format!(", {}/{max} runs", t.run_count),
        None => format!(", {} runs", t.run_count),
    };
    let owner = if show_all_in_guild {
        format!(", owner <@{}>", t.user_id)
    } else {
        String::new()
    };
    let prompt_display = if truncate && t.prompt.chars().count() > LIST_PROMPT_PREVIEW_CHARS {
        format!(
            "{} [use routines action:\"list\", id:{} for full prompt]",
            shorten(&t.prompt, LIST_PROMPT_PREVIEW_CHARS),
            t.id,
        )
    } else {
        t.prompt.clone()
    };
    format!(
        "ID #{} [{status}, {repeat}{mode}{runs}{owner}, next {}]: {prompt_display}",
        t.id,
        local(t.next_run_at, home),
    )
}

#[derive(Clone, Copy)]
enum ManageAction {
    Control,
    Trigger,
    Edit,
}

async fn load_managed_task(
    ctx: &BotCtx,
    asker: &Asker,
    id: i64,
    verb: &str,
    action: ManageAction,
) -> Result<store::RoutineTask> {
    let task = ctx.db.read(move |conn| Ok(store::get(conn, id)?)).await?;
    let Some(task) = task else {
        return Err(user_error(format!("There is no routine #{id}.")));
    };
    if task.guild_id != asker.guild.map(|g| g.get())
        || (task.guild_id.is_none() && task.user_id != asker.user.get())
    {
        return Err(user_error(format!("There is no routine #{id}.")));
    }
    let is_admin = ctx.can_admin(asker.user);
    let is_owner = ctx.is_owner(asker.user);
    let author_is_owner = ctx.is_owner(UserId::new(task.user_id));
    let allowed = match action {
        ManageAction::Control => store::can_manage(&task, asker.user.get(), is_admin || is_owner),
        ManageAction::Trigger => {
            store::can_trigger(&task, asker.user.get(), is_admin, is_owner, author_is_owner)
        }
        ManageAction::Edit => store::can_edit(&task, asker.user.get(), is_owner),
    };
    if !allowed {
        let msg = match action {
            ManageAction::Edit => format!(
                "Only <@{}> (or the bot owner) can {verb} routine #{id}.",
                task.user_id
            ),
            ManageAction::Trigger if author_is_owner => format!(
                "Only <@{}> (the bot owner) can {verb} routine #{id}.",
                task.user_id
            ),
            _ => format!(
                "Only <@{}> or a bot admin can {verb} routine #{id}.",
                task.user_id
            ),
        };
        return Err(user_error(msg));
    }
    Ok(task)
}

#[derive(Default)]
struct SeedResult {
    etag: Option<String>,
    last_modified: Option<String>,
    hash: Option<String>,
    snippet: Option<String>,
    note: Option<String>,
}

async fn seed_watch(url: &str) -> SeedResult {
    match watch::check_url(url, None, None, None, watch::SEED_TIMEOUT).await {
        Ok(WatchCheck::Changed(snap)) => {
            let detail = match snap.item_count {
                Some(n) => format!("{n} {} items", snap.kind.label()),
                None => snap.kind.label().to_string(),
            };
            SeedResult {
                etag: snap.etag,
                last_modified: snap.last_modified,
                hash: Some(snap.hash),
                snippet: Some(snap.snippet),
                note: Some(format!(
                    " Zero-cost watcher seeded from `{}` ({detail}) — unchanged polls cost $0.",
                    watch::display_host(url)
                )),
            }
        }
        Ok(WatchCheck::Unchanged { .. }) => SeedResult::default(),
        Err(err) => SeedResult {
            note: Some(format!(
                " Zero-cost watcher set for `{}` (baseline will be seeded on first poll; initial probe failed: {}).",
                watch::display_host(url),
                shorten(&format!("{err:#}"), 120)
            )),
            ..SeedResult::default()
        },
    }
}

fn acquire_edit_guard(in_flight: &InFlight, id: i64) -> Result<InFlightGuard> {
    InFlightGuard::acquire(in_flight, id).ok_or_else(|| {
        user_error(format!(
            "Routine #{id} is currently running. Wait for it to finish before editing it."
        ))
    })
}

fn has_arg(args: &Value, key: &str) -> bool {
    args.get(key).is_some_and(|v| !v.is_null())
}

/// Parses `max_runs` for `edit_routine`: `0` clears the limit (`None`), positive sets `Some(n)`.
pub fn parse_edit_max_runs(args: &Value) -> Result<Option<u32>> {
    match &args["max_runs"] {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let v = n
                .as_i64()
                .ok_or_else(|| user_error("`max_runs` must be 0 or a positive integer."))?;
            if v < 0 || v > i64::from(u32::MAX) {
                return Err(user_error("`max_runs` must be 0 or a positive integer."));
            }
            Ok((v > 0).then_some(v as u32))
        }
        Value::String(s) => {
            let v: i64 = s
                .trim()
                .parse()
                .map_err(|_| user_error("`max_runs` must be 0 or a positive integer."))?;
            if v < 0 || v > i64::from(u32::MAX) {
                return Err(user_error("`max_runs` must be 0 or a positive integer."));
            }
            Ok((v > 0).then_some(v as u32))
        }
        _ => Err(user_error("`max_runs` must be 0 or a positive integer.")),
    }
}

/// Parses optional positive `max_runs`.
pub fn parse_max_runs(args: &Value) -> Result<Option<u32>> {
    match &args["max_runs"] {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let v = n
                .as_i64()
                .ok_or_else(|| user_error("`max_runs` must be a positive integer."))?;
            if v <= 0 || v > i64::from(u32::MAX) {
                return Err(user_error("`max_runs` must be a positive integer."));
            }
            Ok(Some(v as u32))
        }
        Value::String(s) => {
            let v: i64 = s
                .trim()
                .parse()
                .map_err(|_| user_error("`max_runs` must be a positive integer."))?;
            if v <= 0 || v > i64::from(u32::MAX) {
                return Err(user_error("`max_runs` must be a positive integer."));
            }
            Ok(Some(v as u32))
        }
        _ => Err(user_error("`max_runs` must be a positive integer.")),
    }
}

/// Routine ID as integer or string ("12").
pub fn id_arg(args: &Value) -> Result<i64> {
    let id = &args["id"];
    id.as_i64()
        .or_else(|| id.as_str().and_then(|s| s.trim().parse().ok()))
        .ok_or_else(|| user_error("`id` must be a number from `routines` (`action: \"list\"`)."))
}

fn local(timestamp: i64, zone: Tz) -> String {
    let time = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
    format!(
        "{} {}",
        time.with_timezone(&zone).format("%Y-%m-%d %H:%M"),
        zone.name()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn tool_schemas_are_valid_json_objects() {
        let tools = defs();
        let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        assert_eq!(names, ["routines"]);
        let tool = &tools[0];
        assert!(!tool.description.is_empty());
        assert_eq!(tool.parameters["type"], "object");
        let props = tool.parameters["properties"].as_object().unwrap();
        for key in [
            "action",
            "id",
            "when",
            "prompt",
            "only_if_triggered",
            "watch_url",
            "max_runs",
        ] {
            assert!(props.contains_key(key), "missing property {key}");
        }
        assert_eq!(
            props["action"]["enum"],
            json!(["schedule", "edit", "list", "pause", "resume", "cancel"])
        );
        assert_eq!(tool.parameters["required"], json!(["action"]));
    }

    #[test]
    fn format_routine_line_truncates_only_when_requested() {
        let long_prompt = "a".repeat(LIST_PROMPT_PREVIEW_CHARS + 50);
        let task = store::RoutineTask {
            id: 7,
            guild_id: Some(1),
            channel_id: 2,
            user_id: 3,
            prompt: long_prompt.clone(),
            only_if_triggered: false,
            schedule_text: "daily".into(),
            repeat_rule: Some("every day at 9:00 UTC".into()),
            tz: "UTC".into(),
            next_run_at: 1_771_837_200,
            last_run_at: None,
            last_summary: None,
            run_count: 0,
            max_runs: None,
            paused: false,
            created_at: 1_771_800_000,
            consecutive_failures: 0,
            watch_url: None,
            watch_etag: None,
            watch_last_modified: None,
            watch_hash: None,
            watch_snippet: None,
        };
        let short = format_routine_line(&task, Tz::UTC, false, true);
        assert!(short.contains("id:7 for full prompt"));
        assert!(!short.contains(&long_prompt));

        let full = format_routine_line(&task, Tz::UTC, false, false);
        assert!(full.contains(&long_prompt));
        assert!(!full.contains("for full prompt"));
    }

    #[test]
    fn parse_schedule_enforces_min_interval() {
        let now = Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap();

        // Too frequent for 30-minute minimum.
        let err = parse_schedule("every 15 minutes", now, Tz::UTC, 30).unwrap_err();
        assert!(format!("{err:#}").contains("30 minutes"), "{err:#}");

        // Exactly at 30-minute minimum succeeds.
        let ok = parse_schedule("every 30 minutes", now, Tz::UTC, 30).unwrap();
        assert_eq!(ok.repeat_rule.as_deref(), Some("every 30 minutes"));
        assert_eq!(ok.next_run_at, now.timestamp() + 30 * 60);

        // Hourly rejected if minimum is 120 minutes.
        assert!(parse_schedule("every hour", now, Tz::UTC, 120).is_err());

        // One-off duration works regardless of min_interval_minutes.
        let once = parse_schedule("in 10m", now, Tz::UTC, 60).unwrap();
        assert_eq!(once.repeat_rule, None);
        assert_eq!(once.next_run_at, now.timestamp() + 10 * 60);

        // Past time rejected.
        assert!(parse_schedule("on 2020-01-01 at 10:00", now, Tz::UTC, 30).is_err());
    }

    #[test]
    fn parse_max_runs_and_id_validation() {
        assert_eq!(parse_max_runs(&json!({})).unwrap(), None);
        assert_eq!(parse_max_runs(&json!({"max_runs": 5})).unwrap(), Some(5));
        assert_eq!(parse_max_runs(&json!({"max_runs": "3"})).unwrap(), Some(3));
        assert!(parse_max_runs(&json!({"max_runs": 0})).is_err());
        assert!(parse_max_runs(&json!({"max_runs": -2})).is_err());
        assert!(parse_max_runs(&json!({"max_runs": "abc"})).is_err());

        assert_eq!(parse_edit_max_runs(&json!({"max_runs": 0})).unwrap(), None);
        assert_eq!(
            parse_edit_max_runs(&json!({"max_runs": "0"})).unwrap(),
            None
        );
        assert_eq!(
            parse_edit_max_runs(&json!({"max_runs": 4})).unwrap(),
            Some(4)
        );
        assert!(parse_edit_max_runs(&json!({"max_runs": -1})).is_err());

        assert_eq!(id_arg(&json!({"id": 7})).unwrap(), 7);
        assert_eq!(id_arg(&json!({"id": " 7 "})).unwrap(), 7);
        assert!(id_arg(&json!({"id": "nope"})).is_err());

        assert_eq!(max_total_per_user(0), 10);
        assert_eq!(max_total_per_user(3), 10);
        assert_eq!(max_total_per_user(5), 10);
        assert_eq!(max_total_per_user(8), 16);
    }

    #[test]
    fn edit_guard_rejects_in_flight_routine_and_releases_after_edit() {
        let in_flight = InFlight::default();
        let run_guard = InFlightGuard::acquire(&in_flight, 42).expect("run acquires lock");

        let err = acquire_edit_guard(&in_flight, 42)
            .err()
            .expect("edit must fail while routine is in flight");
        assert!(crate::core::errors::is_user_error(&err));
        assert!(format!("{err:#}").contains("currently running"), "{err:#}");

        // Another routine can still be edited concurrently.
        let other_edit = acquire_edit_guard(&in_flight, 43).expect("other routine editable");
        drop(other_edit);

        // Once the run completes, editing succeeds and blocks overlapping runs while held.
        drop(run_guard);
        let edit_guard = acquire_edit_guard(&in_flight, 42).expect("editable after run finishes");
        assert!(InFlightGuard::acquire(&in_flight, 42).is_none());
        drop(edit_guard);
        assert!(InFlightGuard::acquire(&in_flight, 42).is_some());
    }
}
