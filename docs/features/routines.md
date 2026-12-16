# Routines

Routines let people ask Vivy to proactively wake up on a schedule (once or recurring), check or research something using web search and safe read-only tools, and post an update in the channel. Unlike plain reminders, each routine runs a short one-shot AI turn and remembers its previous summary so watchers know what changed.

## Using it

- **Chat**: ask Vivy naturally to watch, monitor, or periodically report on something (e.g. "check every morning at 9:00 if a new Rust release dropped, and only ping me if there's something new"). Vivy calls the unified `routines` tool (`action`: `schedule`, `edit`, `list`, `pause`, `resume`, `cancel`; legacy per-action names remain accepted as internal aliases).
- **Quiet watcher mode (`only_if_triggered`)**: when enabled, Vivy checks silently and stays quiet when nothing noteworthy or new happened (responding with `NO_NOTIFY`). The check is still recorded in `routines_runs` with `notified = 0`, and her previous notified summary stays intact for the next check.
- **Zero-cost change watchers (`watch_url`)**: pass an HTTP/HTTPS URL (RSS/Atom feed, GitHub Releases Atom/API, Steam news, changelog, or webpage) on `routines` (`action: "schedule"` / `"edit"`). Before waking the AI or spending daily run budget, `watch.rs` polls the URL in Rust with conditional GET (`If-None-Match` / `If-Modified-Since`) and a normalized 128-bit FNV-1a content hash (extracting stable RSS/Atom item IDs/titles or stripping HTML scripts/styles/comments). Unchanged polls cost **\$0**, advance `next_run_at` cleanly, and never consume `max_runs_per_day`. When content actually changes, Vivy receives `<watch_update>` with the previous and current snapshots and summarizes what's new.
- **Routines in `/dashboard`**: an ephemeral Components V2 manager of your scheduled routines in the current server or DM (admins and the bot owner see all server routines), with paginated list + detail views, **➕ New Routine** modal, **🔄 Refresh**, **Pause / Resume** (disabled while a run is in flight), live-progress **⚡ Run**, **✏️ Edit** modal (including `only_if_triggered` quiet toggle and editable one-off timestamps), **📄 View Full Prompt** for long prompts, and 2-step **🗑️ Cancel** buttons tailored to caller permissions.
- **One-click controls on notifications**: every recurring routine notification includes compact **⏸️ Pause** and **🗑️ Cancel** buttons (Cancel opens an ephemeral 2-step confirmation) so you can silence a noisy watcher safely. Only the routine's creator or a bot admin may manage it.

## Settings

Configured under `[features.routines]` in `config.toml` (plus the common feature gates `enabled`, `guilds`, `deny_guilds`, `channels`, `deny_channels`):

| Key | Default | What it controls |
|---|---|---|
| `max_active_per_user` | `5` | Maximum active (non-paused) routines per user (enforced on create and resume). Total routines (active + paused) are also capped at `max(max_active_per_user * 2, 10)`. |
| `max_runs_per_day` | `24` | Daily UTC execution budget per server (or per user in DMs). `0` disables the cap. |
| `min_interval_minutes` | `30` | Minimum allowed interval for recurring schedules. |
| `max_tool_rounds` | `4` | Maximum tool-call rounds during a single routine run. |
| `job` | `None` (`"routines"`) | Optional AI job name under `[ai.<provider>.jobs.<job>]`. Built-in `"routines"` enables web search and disables code execution and batch mode. Note: a custom job name defaults to `code = true` unless `code = false` is explicitly set in that job's TOML section. |

## Files

All in `src/features/routines/`, sharing the natural-language time parser in `src/util/schedule.rs` (also used by `reminders`):

| File | What it holds |
|---|---|
| `store.rs` | SQLite migrations and queries for `routines_tasks` and `routines_runs`, plus creator/admin auth (`can_manage`). |
| `tools.rs` | Unified `routines` chat tool (`schedule`, `edit`, `list`, `pause`, `resume`, `cancel`) and schedule / `min_interval_minutes` validation. |
| `ui.rs` | Plain Discord notification formatting, `/dashboard` Routines list/detail V2 views, edit modal, interactive buttons, and custom IDs (`Action`). |
| `scheduler.rs` | Background scheduler loop, zero-cost `watch_url` pre-check, daily budget and feature gate checks, safe read-only tool runner, `NO_NOTIFY` detection, and auto-pause after 5 consecutive failures. |
| `watch.rs` | SSRF-safe HTTP/RSS/Atom/HTML/JSON change watcher (`PublicOnlyDns`, per-hop redirect validation, conditional GET, normalized FNV-1a hashing, 2 MiB cap). |
| `mod.rs` | `Routines` struct, `Settings`, `Feature` trait wiring, control panel stats, and button handlers. |

## Safety & guardrails

- **Fail-closed read-only tool allowlist**: routine runs only expose tools explicitly listed in `scheduler::ALLOWED_TOOLS` (web search/fetch, time, read-only channel/message/server/avatar/answer/emoji/wheel/game & snail leaderboard/music track/interactive card queries, `recall_memory`, sandbox/page tools, and owner-only `antigravity_task`), using provider-aware `Feature::tools_for_provider`. Mutating or scheduling tools (`ai_blocklist`, `routines`, `reminders`, media, voice, cards writes, physics, reactions, polls, mood, memory writes, and any future tools) are never exposed. Tool arguments are also filtered to declared schema properties.
- **Per-task concurrency & pre-send re-check**: a shared in-flight guard (`Mutex<HashSet<i64>>`) prevents overlapping scheduled and manual runs of the same routine, daily budget slots are reserved atomically in SQLite (`TransactionBehavior::Immediate`) before the AI turn runs, `(exists, paused)` is re-checked right before posting to Discord, and `max_runs` deletion happens atomically inside `store::record_success`.
- **Minimum interval & per-user caps**: recurring schedules faster than `min_interval_minutes` are rejected at creation time; active routines are capped at `max_active_per_user` and total (active + paused) routines at `max(max_active_per_user * 2, 10)`, enforced atomically inside `IMMEDIATE` SQLite transactions on both create (`add_if_under_limit`) and resume (`resume_if_under_limit`). Multi-chunk notifications do not retry the whole routine if a later chunk fails after chunk 1 has already been posted.
- **Daily budget**: once a server or DM scope hits `max_runs_per_day`, further due runs are deferred until the next UTC day.
- **Auto-pause on repeated failures**: after 5 consecutive failures (`MAX_CONSECUTIVE_FAILURES`), the routine is automatically paused and a warning is logged. Resuming clears the failure counter.
- **Authorization & guild scoping**: only the creator or a user in `admins` (`config.toml`) in the routine's own guild/DM scope can pause, resume, run, or cancel a routine.

## Custom IDs

Built and parsed only in `ui::Action`:

| ID | Action |
|---|---|
| `routines:pause:<id>` | Pause routine `<id>` |
| `routines:resume:<id>` | Resume routine `<id>` (checks `max_active_per_user`) |
| `routines:cancel:<id>` | Cancel and delete routine `<id>` |
| `routines:run:<id>` | Run routine `<id>` immediately (deferred interaction) |

## Tables

From `store::MIGRATIONS` (migrations 1–2):

- `routines_tasks`: `id`, `guild_id`, `channel_id`, `user_id`, `prompt`, `only_if_triggered`, `schedule_text`, `repeat_rule`, `tz`, `next_run_at`, `last_run_at`, `last_summary`, `run_count`, `max_runs`, `paused`, `created_at`, `consecutive_failures`, plus zero-cost watcher columns (migration 2): `watch_url`, `watch_etag`, `watch_last_modified`, `watch_hash`, `watch_snippet`.
- `routines_runs`: `id`, `task_id`, `scope`, `ran_at`, `notified`, `summary`, `error` (kept for 30 days for daily budget accounting and control panel stats even after one-off tasks finish).

## Control panel & background loops

- **Stats** (`Feature::stats`): `Active`, `Paused`, `Next run` (when any active routine exists), and `Runs today`.
- **Timer**: registered as `ctx.timers.add("Routines", "at the next routine")`, waking on `Notify` or the next due `next_run_at` (sleeping at most 1 hour) and stopping cleanly on `ctx.shutdown`.
