# Routines

Routines let people ask Vivy to proactively wake up on a schedule (once or recurring), check or research something using web search and safe read-only tools, and post an update in the channel. Unlike plain reminders, each routine runs a short one-shot AI turn and remembers its previous summary so watchers know what changed.

## Using it

- **Chat**: ask Vivy naturally to watch, monitor, or periodically report on something (e.g. "check every morning at 9:00 if a new Rust release dropped, and only ping me if there's something new"). Vivy calls `schedule_routine`, `list_routines`, and `cancel_routine`.
- **Quiet watcher mode (`only_if_triggered`)**: when enabled, Vivy checks silently and stays quiet when nothing noteworthy or new happened (responding with `NO_NOTIFY`). The check is still recorded in `routines_runs` with `notified = 0`, and her previous notified summary stays intact for the next check.
- **`/routines`**: an ephemeral list of your scheduled routines in the current server or DM (or all server routines if you are in `admins` in `config.toml`), with interactive **Pause / Resume**, **Run**, and **Cancel** buttons for up to 5 routines.
- **One-click stop on notifications**: every recurring routine notification includes compact **⏸ Pause** and **🗑 Cancel** buttons so you can silence a noisy watcher immediately. Only the routine's creator or a bot admin may manage it.

## Settings

Configured under `[features.routines]` in `config.toml` (plus the common feature gates `enabled`, `guilds`, `deny_guilds`, `channels`, `deny_channels`):

| Key | Default | What it controls |
|---|---|---|
| `max_active_per_user` | `5` | Maximum active (non-paused) routines per user (enforced on create and resume). |
| `max_runs_per_day` | `24` | Daily UTC execution budget per server (or per user in DMs). `0` disables the cap. |
| `min_interval_minutes` | `30` | Minimum allowed interval for recurring schedules. |
| `max_tool_rounds` | `4` | Maximum tool-call rounds during a single routine run. |
| `job` | `None` (`"routines"`) | Optional AI job name under `[ai.<provider>.jobs.<job>]`. Built-in `"routines"` enables web search and disables code execution and batch mode. |

## Files

All in `src/features/routines/`, sharing the natural-language time parser in `src/util/schedule.rs` (also used by `reminders`):

| File | What it holds |
|---|---|
| `store.rs` | SQLite migrations and queries for `routines_tasks` and `routines_runs`, plus creator/admin auth (`can_manage`). |
| `tools.rs` | Chat tools (`schedule_routine`, `list_routines`, `cancel_routine`) and schedule / `min_interval_minutes` validation. |
| `commands.rs` | The `/routines` slash command. |
| `ui.rs` | Plain Discord notification formatting, `/routines` list rendering, interactive buttons, and custom IDs (`Action`). |
| `scheduler.rs` | Background scheduler loop, daily budget and feature gate checks, safe read-only tool runner, `NO_NOTIFY` detection, and auto-pause after 5 consecutive failures. |
| `mod.rs` | `Routines` struct, `Settings`, `Feature` trait wiring, control panel stats, and button handlers. |

## Safety & guardrails

- **No recursive scheduling or side-effect loops**: routine runs explicitly exclude `schedule_routine`, `cancel_routine`, `create_reminder`, `edit_reminder`, `cancel_reminder`, `draw_picture`, `send_voice_message`, `create_interactive_card`, `edit_media`, physics renders, reactions, polls, blocklist, mood, and memory writes (`scheduler::EXCLUDED_TOOLS`). Tool arguments are also filtered to declared schema properties.
- **Minimum interval enforcement**: recurring schedules faster than `min_interval_minutes` are rejected at creation time.
- **Daily budget**: once a server or DM scope hits `max_runs_per_day`, further due runs are deferred until the next UTC day.
- **Auto-pause on repeated failures**: after 5 consecutive failures (`MAX_CONSECUTIVE_FAILURES`), the routine is automatically paused and a warning is logged. Resuming clears the failure counter.
- **Authorization**: only the creator or a user in `admins` (`config.toml`) can pause, resume, run, or cancel a routine.

## Custom IDs

Built and parsed only in `ui::Action`:

| ID | Action |
|---|---|
| `routines:pause:<id>` | Pause routine `<id>` |
| `routines:resume:<id>` | Resume routine `<id>` (checks `max_active_per_user`) |
| `routines:cancel:<id>` | Cancel and delete routine `<id>` |
| `routines:run:<id>` | Run routine `<id>` immediately (deferred interaction) |

## Tables

From `store::MIGRATIONS` (migration 1):

- `routines_tasks`: `id`, `guild_id`, `channel_id`, `user_id`, `prompt`, `only_if_triggered`, `schedule_text`, `repeat_rule`, `tz`, `next_run_at`, `last_run_at`, `last_summary`, `run_count`, `max_runs`, `paused`, `created_at`, `consecutive_failures`.
- `routines_runs`: `id`, `task_id`, `scope`, `ran_at`, `notified`, `summary`, `error` (kept for 30 days for daily budget accounting and control panel stats even after one-off tasks finish).

## Control panel & background loops

- **Stats** (`Feature::stats`): `Active`, `Paused`, `Next run` (when any active routine exists), and `Runs today`.
- **Timer**: registered as `ctx.timers.add("Routines", "at the next routine")`, waking on `Notify` or the next due `next_run_at` (sleeping at most 1 hour) and stopping cleanly on `ctx.shutdown`.
