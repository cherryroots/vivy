//! Chat tools for routines: `schedule_routine`, `edit_routine`, `list_routines`,
//! `cancel_routine`, `pause_routine`, `resume_routine`.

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

/// Maximum total (active + paused) routines one user may store: `max_active_per_user * 2`,
/// with a floor of `10` so paused routines cannot be created without bound.
pub fn max_total_per_user(max_active_per_user: usize) -> usize {
    max_active_per_user.saturating_mul(2).max(10)
}

pub fn defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "schedule_routine",
            description: "Schedules a proactive background task where Vivy wakes up later (once or on a repeating schedule), researches, runs sandbox scripts (`sandbox_run` / `sandbox_workspace`), refreshes published pages (`publish_page`), and posts an update in this channel. Use this when someone asks you to periodically watch, check, monitor, refresh a dashboard, or report on something (unlike a plain reminder).",
            parameters: json!({
                "type": "object",
                "properties": {
                    "when": {
                        "type": "string",
                        "description": "When to run, in English: \"in 2h\", \"tomorrow at 9am\", \"every 30 minutes\", \"every 2 hours\", \"every day at 9:00\", \"every weekday at 8:30\", \"every monday at 10:00\", \"weekly\", \"monthly\", \"every month on the 1st at 9:00\". Times without a zone use the asker's timezone."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "What Vivy should check, research, or do when the routine fires."
                    },
                    "only_if_triggered": {
                        "type": "boolean",
                        "description": "When true, Vivy stays silent unless something noteworthy or new is found since the last run. Defaults to true when `watch_url` is set, otherwise false."
                    },
                    "watch_url": {
                        "type": "string",
                        "description": "Optional public http(s) URL (RSS/Atom feed, GitHub releases Atom/API, Steam news, changelog, or webpage) to pre-check cheaply in Rust via ETag/content hash before waking the AI. When unchanged, costs $0 and stays silent. Prefer setting this for release, patch-note, feed, or page watchers!"
                    },
                    "max_runs": {
                        "type": "integer",
                        "description": "Optional positive integer: stop automatically after this many runs."
                    }
                },
                "required": ["when", "prompt"],
            }),
        },
        ToolDef {
            name: "edit_routine",
            description: "Updates an existing scheduled routine in place by ID without changing its ID. Pass only the fields you want to change; omitted fields stay as they are. Only the creator (or the bot owner in a server) can edit a routine.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "integer",
                        "description": "Routine ID from list_routines."
                    },
                    "when": {
                        "type": "string",
                        "description": "New schedule in English (same format as schedule_routine). Reschedules the next run."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "New instructions for what Vivy should check, research, or do when the routine fires."
                    },
                    "only_if_triggered": {
                        "type": "boolean",
                        "description": "Toggle quiet watcher mode (stay silent unless something noteworthy or new is found)."
                    },
                    "watch_url": {
                        "type": "string",
                        "description": "New public http(s) URL for the zero-cost change watcher, or empty string \"\" to remove the watcher."
                    },
                    "max_runs": {
                        "type": "integer",
                        "description": "New positive total run limit, or 0 to remove the run limit."
                    }
                },
                "required": ["id"],
            }),
        },
        ToolDef {
            name: "list_routines",
            description: "Lists active and paused scheduled routines for the asker in this server or DM (or all routines in this server for bot admins), with IDs, schedules, and next run times.",
            parameters: json!({"type": "object", "properties": {}}),
        },
        ToolDef {
            name: "cancel_routine",
            description: "Cancels and deletes a scheduled routine by ID. Only the creator or a bot admin can cancel it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "Routine ID from list_routines."}
                },
                "required": ["id"],
            }),
        },
        ToolDef {
            name: "pause_routine",
            description: "Pauses an active scheduled routine or watcher by ID without deleting it, so it can be resumed later. Only the creator or a bot admin can pause it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "Routine ID from list_routines."}
                },
                "required": ["id"],
            }),
        },
        ToolDef {
            name: "resume_routine",
            description: "Resumes a paused scheduled routine or watcher by ID. Only the creator or a bot admin can resume it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "Routine ID from list_routines."}
                },
                "required": ["id"],
            }),
        },
    ]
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

    match name {
        "schedule_routine" => {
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

            let (active, total) = ctx
                .db
                .call(move |conn| {
                    Ok((
                        store::count_active_for_user(conn, user)?,
                        store::count_total_for_user(conn, user)?,
                    ))
                })
                .await?;
            if active >= cfg.max_active_per_user {
                return Err(user_error(format!(
                    "The asker already has {active} active routines (limit: {}). Pause or cancel one first with /routines.",
                    cfg.max_active_per_user
                )));
            }
            let max_total = max_total_per_user(cfg.max_active_per_user);
            if total >= max_total {
                return Err(user_error(format!(
                    "The asker already has {total} routines including paused ones (limit: {max_total}). Cancel one first with /routines."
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
            let id = ctx.db.call(move |conn| Ok(store::add(conn, &new)?)).await?;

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
        "edit_routine" => {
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
        "list_routines" => {
            let is_admin = ctx.is_admin(asker.user);
            let guild = asker.guild.map(|g| g.get());
            let show_all_in_guild = is_admin && guild.is_some();
            let list = ctx
                .db
                .call(move |conn| {
                    if let Some(guild_id) = guild
                        && is_admin
                    {
                        Ok(store::list_for_guild(conn, guild_id)?)
                    } else {
                        Ok(store::list_for_user(conn, user, guild)?)
                    }
                })
                .await?;
            if list.is_empty() {
                return Ok((false, "No scheduled routines.".to_string()));
            }
            let lines: Vec<String> = list
                .iter()
                .map(|t| {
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
                    format!(
                        "ID #{} [{status}, {repeat}{mode}{runs}{owner}, next {}]: {}",
                        t.id,
                        local(t.next_run_at, home),
                        t.prompt,
                    )
                })
                .collect();
            Ok((false, lines.join("\n")))
        }
        "cancel_routine" => {
            let id = id_arg(args)?;
            let _task = load_managed_task(ctx, asker, id, "cancel", ManageAction::Control).await?;
            ctx.db
                .call(move |conn| Ok(store::delete(conn, id)?))
                .await?;
            Ok((true, format!("Routine #{id} cancelled.")))
        }
        "pause_routine" => {
            let id = id_arg(args)?;
            let task = load_managed_task(ctx, asker, id, "pause", ManageAction::Control).await?;
            if task.paused {
                return Ok((false, format!("Routine #{id} is already paused.")));
            }
            ctx.db.call(move |conn| Ok(store::pause(conn, id)?)).await?;
            Ok((
                true,
                format!(
                    "Routine #{id} paused. You can resume it anytime in chat or via /routines."
                ),
            ))
        }
        "resume_routine" => {
            let id = id_arg(args)?;
            let task = load_managed_task(ctx, asker, id, "resume", ManageAction::Trigger).await?;
            if !task.paused {
                return Ok((false, format!("Routine #{id} is already active.")));
            }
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
            let effective_next = next.unwrap_or(task.next_run_at);
            ctx.db
                .call(move |conn| Ok(store::resume(conn, id, next)?))
                .await?;
            Ok((
                true,
                format!(
                    "Routine #{id} resumed. Next run: {} (<t:{effective_next}:f>).",
                    local(effective_next, home)
                ),
            ))
        }
        _ => Err(user_error(format!("routines has no tool named {name}"))),
    }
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
    let task = ctx.db.call(move |conn| Ok(store::get(conn, id)?)).await?;
    let Some(task) = task else {
        return Err(user_error(format!("There is no routine #{id}.")));
    };
    if task.guild_id != asker.guild.map(|g| g.get())
        || (task.guild_id.is_none() && task.user_id != asker.user.get())
    {
        return Err(user_error(format!("There is no routine #{id}.")));
    }
    let is_admin = ctx.is_admin(asker.user);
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
        .ok_or_else(|| user_error("`id` must be a number from list_routines."))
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
        assert_eq!(
            names,
            [
                "schedule_routine",
                "edit_routine",
                "list_routines",
                "cancel_routine",
                "pause_routine",
                "resume_routine",
            ]
        );
        for tool in &tools {
            assert!(!tool.description.is_empty());
            assert_eq!(tool.parameters["type"], "object");
            assert!(tool.parameters["properties"].is_object());
        }
        // Check schedule_routine required and optional properties.
        let sched = &tools[0];
        let props = sched.parameters["properties"].as_object().unwrap();
        for key in [
            "when",
            "prompt",
            "only_if_triggered",
            "watch_url",
            "max_runs",
        ] {
            assert!(props.contains_key(key), "missing property {key}");
        }
        assert_eq!(sched.parameters["required"], json!(["when", "prompt"]));

        // Check edit_routine requires id and exposes all editable fields.
        let edit = &tools[1];
        let edit_props = edit.parameters["properties"].as_object().unwrap();
        for key in [
            "id",
            "when",
            "prompt",
            "only_if_triggered",
            "watch_url",
            "max_runs",
        ] {
            assert!(edit_props.contains_key(key), "missing edit property {key}");
        }
        assert_eq!(edit.parameters["required"], json!(["id"]));

        // Check cancel/pause/resume require id.
        assert_eq!(tools[3].parameters["required"], json!(["id"]));
        assert_eq!(tools[4].parameters["required"], json!(["id"]));
        assert_eq!(tools[5].parameters["required"], json!(["id"]));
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
