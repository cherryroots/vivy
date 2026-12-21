# How Vivy is put together

This is a guide to the code: how the parts fit, what happens when the bot starts, and how a Discord event reaches a feature. Each feature has its own page under [`features/`](features/), and [`ai.md`](ai.md) covers the AI providers. [`feature-map.md`](feature-map.md) is the overview of what exists.

## The four parts

```
src/
  lib.rs         crate root exposing core, ai, util, and features for integration tests
  main.rs        start-up: config, database, AI, Discord
  bin/           standalone daemon binaries (vivy-sandboxd, vivy-agyd)
  core/          what every feature shares: the Feature trait, the dispatcher, config, db, logging
  ai/            talking to AI models (Claude, OpenAI, Gemini), behind one trait
  util/          helpers with no feature knowledge: splitting messages, media, pictures, telemetry
  features/      one folder per feature, listed in features/mod.rs
worker/          standalone Windows system-tray GPU render worker crate (`vivy-worker`, zero tokio)
scripts/         headless Python workers for media_studio and MuJoCo physics/games
sandbox/         gVisor sandbox image, Caddy pages config, and preinstalled Python helpers (`vivy_tts`, `vivy_browse`)
```

| Part | May use | Knows about features? |
|---|---|---|
| `core` | `ai` | No. It only sees the `Feature` trait. |
| `ai` | `util` | No |
| `util` | nothing of ours | No |
| a feature | `core`, `ai`, `util` | Only itself |

## The three rules

1. **Features never import each other.** A feature may use `core`, `ai` and `util`, nothing else. When features need each other, they go through the core: chat tools (a feature offers a tool, chat runs it), chat context (a feature adds a few lines to each question), bot events (a feature publishes, others may listen), and the status picture (each feature adds its own stats). Chat never imports reminders, and reminders never import chat.
2. **A feature declares everything it adds in one place**, its `impl Feature`: commands, mention prefixes, tools, tables, background tasks, stats. Nothing is registered by hand anywhere else.
3. **Logic, storage and Discord are separate files.** Pure logic (the reminder parser `reminders/parse.rs`, the wheel ledger `wheel/ledger.rs`, memory's folder commands `memory/folder.rs`, snail link keys `snails/links.rs`) takes plain values and returns plain values, so it is tested without Discord or a database. SQL lives in each feature's `store.rs` (or a `store/` folder once it grows big, like snails'). The Discord code in between only turns events into calls to those two.

## What happens at startup

All of this is in `src/main.rs`, top to bottom:

1. **Secrets and settings.** `dotenvy` loads `.env` into the environment. `Config::load` reads `config.toml` (or the file `VIVY_CONFIG` names). A missing file isn't an error: every feature is then on everywhere, with a warning.
2. **Logging & optional telemetry.** `util::telemetry::init_sentry("vivy")` initializes Sentry/GlitchTip only when `SENTRY_DSN` is non-empty (zero threads, sockets, or allocations when unset/empty), keeping the `SentryGuard` alive until shutdown (`flush(3s)`). `logging::init` sets up `tracing` (attaching `telemetry::sentry_layer()` and chaining `std::panic::take_hook()`). Lines meant for the Discord log channel wait in a queue until the bot is connected, so even startup errors reach Discord.
3. **Features.** `features::all()` builds the list of every feature.
4. **Database.** `Db::open` opens the SQLite file with one WAL writer connection and a pool of 3 read-only WAL reader connections (`READ_POOL_SIZE = 3`). Migrations run for the core, for Claude's upload, URL-cache, and cache-ping tables, then for every feature (followed by Snails' re-entrant `migrate_picture_crops` backfill). Passing `--compact-db` on the CLI (honoring `VIVY_CONFIG`) runs `Db::compact_offline` instead of starting the bot: it switches to `DELETE` journal mode, sets `page_size = 16384` and `auto_vacuum = INCREMENTAL`, runs `VACUUM`, restores `WAL`, and exits.
5. **AI & background maintenance.** `ai_from_env` builds the chat provider that `provider` under `[ai]` names, plus the `fallback` one, from the keys in `.env`, and every other provider with a key there, for features that pick their own (the Hunger Games on OpenAI). Gemini's HTTP client waits up to 15 minutes for a slow answer, since it can think that long without sending anything. Right after `Db::open` and `ai_from_env` (before connecting to Discord), `main::run` spawns the hourly `DB maintenance` timer (`spawn_db_maintenance`), plus `KeepWarm`, `PageStore` cleanup (when pages are enabled), and `Spend::follow_bill` whenever `ANTHROPIC_ADMIN_KEY` or `OPENAI_ADMIN_KEY` is set.
6. **Commands.** Every feature's slash commands are collected, each tagged with its feature's name (`FeatureCommand`), so the gate check knows whose command it is.
7. **Connect.** Twilight's `Http` client reads the bot user (`current_user`) and calls `current_user_application()` once at startup, reusing the response for both `application_id` and `app_owners`. The gateway connections ("shards", one per 2500 servers, so one for Vivy) are made with the intents the bot needs; Message Content and Presences are privileged and must be turned on in the Developer Portal (without them Discord closes the connection with code 4014). The `DefaultInMemoryCache` tracks only the 7 resource types Vivy actually reads (`CHANNEL | EMOJI | GUILD | MEMBER | PRESENCE | ROLE | USER`), omitting unused message/voice/stage/sticker/integration caches. The `BotCtx` is built and the log channel poster starts. Then one task per shard reads its events (`run_shard`): the cache sees each event first, then the dispatcher. On the first Ready, `on_first_ready` is spawned on `bot.tasks` so gateway heartbeats keep running while it registers slash commands globally (and clears voltgpt's old per-server ones), starts delivering bot events, and calls `start` on every enabled feature. Then the 🟢 Started line goes to the log channel.
8. **Shutdown.** Ctrl+C or SIGTERM (`systemctl stop`) cancels `shutdown` and closes the gateway first (giving shard tasks up to 2 seconds to exit cleanly so no new events arrive during draining). Then `tasks.close()` and `tasks.wait()` give background tasks and in-flight handlers up to 10 seconds to finish (the control panel uses that time to show OFFLINE). Next, `bot.db.shutdown().await` runs `PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);` on `self.writer`. Finally, the Discord log poster's own shutdown token is cancelled so shutdown notices and any drain warnings are flushed to the log channel. When no `log_channel` is configured, `log_queue` is dropped at startup so log lines aren't buffered in memory.

## The `Feature` trait

Every feature is a struct that implements `Feature` (`src/core/feature.rs`). Every method has a default that does nothing, so a feature only writes the ones it needs. Trimmed:

```rust
#[async_trait]
pub trait Feature: Send + Sync + 'static {
    /// Also the `[features.<name>]` config section, the start of its button IDs, and its log label.
    fn name(&self) -> &'static str;

    // Declarations, read once at startup or synchronously on autocomplete.
    fn commands(&self) -> Vec<Command>;                          // slash commands
    fn migrations(&self) -> &'static [&'static str];             // its tables
    fn interests(&self) -> EventInterests;                     // which passive events to receive
    fn mention_prefixes(&self) -> &'static [&'static str];       // "remind me", ...
    fn tools(&self) -> Vec<ToolDef>;                             // functions the chat model may call
    fn tools_for_provider(&self, _opens_files: bool) -> Vec<ToolDef>; // provider-aware tool defs
    fn tool_status(&self, tool: &str, args: &Value) -> Option<&'static str>;  // "🎨 Drawing…" while one runs
    fn dynamic_tool_status(&self, tool: &str, args: &Value) -> Option<String>; // arg-specific live status
    fn tool_concurrency(&self, tool: &str, args: &Value) -> ToolConcurrency;   // ReadOnly (parallel) vs Mutating
    async fn run_tool(&self, ctx, asker: &Asker, name, args) -> Result<String>;
    async fn run_tool_with_pictures(&self, ctx, asker, name, args) -> Result<ToolReply>; // text + pictures
    async fn chat_context(&self, ctx, asker: &Asker, fresh: bool) -> Result<Option<String>>;
    async fn stats(&self, ctx) -> Result<Vec<Stat>>;             // a card on the status picture
    async fn panels(&self, ctx) -> Result<Vec<Panel>>;           // a box of text on it
    fn dashboard_tabs(&self, ctx: &BotCtx, req: &DashboardCtx) -> Vec<DashboardTab>; // lightweight autocomplete tabs

    // Lifecycle.
    async fn start(&self, ctx) -> Result<()>;                    // spawn background tasks here

    // Events.
    async fn on_mention(&self, ctx, msg, rest: &str) -> Result<Mention>;
    async fn on_message(&self, ctx, msg) -> Result<()>;
    async fn on_reaction_add(&self, ctx, reaction) -> Result<()>;
    async fn on_message_edit(&self, ctx, event) -> Result<()>;
    async fn on_messages_deleted(&self, ctx, channel, messages) -> Result<()>;
    async fn on_component(&self, ctx, interaction, action: &str) -> Result<()>;
    async fn on_modal(&self, ctx, interaction, action: &str) -> Result<()>;
    async fn on_bot_event(&self, ctx, event: &BotEvent) -> Result<()>;
}
```

`#[async_trait]` is a macro that lets a trait have `async fn`s and still be used as `dyn Feature`. `Send + Sync + 'static` means a feature can be shared between threads, which tokio needs.

The whole bot is the list in `src/features/mod.rs`:

```rust
pub fn all() -> Vec<Arc<dyn Feature>> {
    vec![
        Arc::new(reminders::Reminders::default()),
        Arc::new(wheel::Wheel),
        Arc::new(control_panel::ControlPanel),
        Arc::new(memory::Memory),
        Arc::new(snails::Snails::default()),
        Arc::new(voice::Voice),
        Arc::new(drawing::Drawing),
        Arc::new(games::Games),
        Arc::new(tinyfish::TinyFish),
        Arc::new(chat::Chat::default()),
    ]
}
```

`Arc<dyn Feature>` is a shared pointer to "some type that implements `Feature`", so different structs can sit in one list.

Which feature uses which hook:

| Hook | chat | reminders | wheel | memory | snails | voice | drawing | control_panel | games | tinyfish |
|---|---|---|---|---|---|---|---|---|---|---|
| `commands` | ✓ | ✓ | ✓ | ✓ | ✓ | | | | ✓ | |
| `migrations` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | |
| `interests` | `MESSAGES \| REACTIONS` | | | `BOT_EVENTS` | `MESSAGES \| MESSAGE_EDITS \| MESSAGE_DELETES` | | | | | |
| `mention_prefixes` | `""` | `remind me`, ... | | | | | | | | |
| `tools` / `run_tool` / `tool_status` | ✓ | ✓ | ✓ | ✓ | | ✓ | ✓ | | | ✓ |
| `chat_context` | | | | ✓ | | | | | | |
| `stats` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | | | |
| `panels` | | | | ✓ | | | | | | |
| `start` | ✓ | ✓ | ✓ | ✓ | ✓ | | | ✓ | | |
| `on_mention` | ✓ | ✓ | | | | | | | | |
| `on_message` | ✓ | | | | ✓ | | | | | |
| `on_reaction_add` | ✓ | | | | | | | | | |
| `on_message_edit` | | | | | ✓ | | | | | |
| `on_messages_deleted` | | | | | ✓ | | | | | |
| `on_component` | | ✓ | ✓ | ✓ | | | | ✓ | ✓ | |
| `on_modal` | | ✓ | ✓ | | | | | | | |
| `on_bot_event` | | | | ✓ | | | | | | |

## How events reach features

The dispatcher (`src/core/dispatcher.rs`) gets every Discord event from the shard tasks in `main.rs` and hands it to the features that declared matching `EventInterests` and are allowed where it happened (see "Config and gating"). Event payloads (`Message`, `Reaction`, `MessageUpdate`, deleted message IDs, and `BotEvent`) are wrapped in `Arc` once per event instead of pre-cloning per feature, and `strip_mentions` trims leading bot mentions without heap-allocating `format!` strings.

| Event | Who gets it |
|---|---|
| A message from a human | Features whose `interests()` includes `EventInterests::MESSAGES` (`chat`, `snails`). Messages from bots are dropped. |
| A message that @-mentions the bot | Also: the mention at the start is removed (later ones stay, so "stop being mean to @Vivy" keeps its last word), and the feature whose `mention_prefixes` match the start of the text gets `on_mention` with the rest. Matching ignores case, needs a whole word ("remind" doesn't match "reminders") and the longest prefix wins. Chat declares the empty prefix `""`, so it gets every mention nobody else claimed. A feature that can't use the mention returns `Mention::PassOn`, and chat gets the whole text instead: "remind me what the movie was called" gets an answer instead of an error. |
| A reaction | Features whose `interests()` includes `EventInterests::REACTIONS` (`chat`), except the bot's own reactions. |
| An edit (or a link preview Discord adds later) | Features whose `interests()` includes `EventInterests::MESSAGE_EDITS` (`snails`), except edits of bot messages. |
| A deleted message, or many at once | Features whose `interests()` includes `EventInterests::MESSAGE_DELETES` (`snails`). |
| A button, select menu or modal | IDs look like `reminders:snooze:12:10`. The part before the first `:` picks the feature, and it gets the rest (`snooze:12:10`) as `action`. An ID matching no feature (an old voltgpt button) gets "This button is from an older version of the bot". |
| A slash command | The feature that declared it runs it, only where that feature is allowed (elsewhere the user is told it's turned off). An autocomplete request is gated the same way (returning no choices where the feature is turned off) before reaching the command's suggester; `/dashboard` autocomplete uses `Feature::dashboard_tabs` synchronously after `allows_with_parent_async`, so typing never triggers SQLite, disk, or sandbox RPCs. |
| A `BotEvent` | Enabled features whose `interests()` includes `EventInterests::BOT_EVENTS` (`memory`) receive `on_bot_event` (see "How features talk to each other"). |

**Every handler runs in its own tokio task** (`dispatcher::run`), inside a tracing span that names the feature, server, channel, user and message. Even one-off component/modal replies (stale buttons or turned-off features) are spawned on `ctx.tasks` so the shard loop never awaits HTTP. A slow handler never holds up the others, and a panic only ends that one task (the panic hook logs it). In voltgpt a panic in a handler crashed the whole bot. The tasks are spawned on `ctx.tasks`, so at shutdown the bot waits for them (within the same 10 seconds) instead of cutting off an answer or a database write halfway.

**Errors.** Handlers return `anyhow::Result`. When one fails, the dispatcher logs the error with its whole chain of causes and tells the user something: a reply for a message, a private (ephemeral) message for a button or command. Most errors become "Something went wrong. The error was logged." An error made with `user_error("...")` (`src/core/errors.rs`) is meant for the user and is shown as written, without an error in the log.

## Commands, buttons and modals

`src/core/interaction.rs` is the layer between Discord's interactions and the features. A command's options are a struct (or an enum of subcommands) that derives `CommandModel` and `CreateCommand` from the `twilight-interactions` crate. The same type tells Discord what the command looks like and reads the options back, and its doc comments become the descriptions Discord shows:

```rust
#[derive(CommandModel, CreateCommand)]
#[command(name = "timezone", desc = "Set your timezone")]
pub struct TimezoneCommand {
    /// A zone like Europe/Oslo. Leave empty to see yours.
    #[command(autocomplete = true)]
    zone: Option<String>,
}

pub fn timezone() -> Command {
    Command::slash::<TimezoneCommand>(|ctx| Box::pin(set_timezone(ctx)))
        .autocomplete(|_, typed| Box::pin(autocomplete_zone(typed)))
}

async fn set_timezone(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();                    // answers only the user sees
    let TimezoneCommand { zone } = ctx.parse()?;  // the options, typed
    ctx.say("Saved.").await?;
    Ok(())
}
```

An enum deriving the same traits is a command with subcommands (`/memory show`, `/memory forget`), and an enum inside it is a group of subcommands. `Command::message` makes a right-click "Apps" command on a message (Check Snail), and `.guild_only()` hides a command in DMs. `CommandCtx` has `say`, `send(Draft)`, `defer` and `parse`. A test in `features/mod.rs` checks every command against Discord's rules (`twilight-validate`), so a description that's too long fails `cargo test`, not the start.

Buttons and menus come to `on_component` as a `ComponentInteraction`, modals to `on_modal` as a `ModalInteraction`. Both answer through the `Respond` trait: `create_response(ctx, Response::...)` with a new message, an update of the message the button is on, a modal, or an acknowledgement; or `defer` / `defer_ephemeral` first and `edit_response` after.

Messages are built with `Draft` (`util/discord.rs`): `Draft::new().content(..).embed(..).components(..).file(..).reply_to(..)`, then `.send(http, channel)` or `.edit(...)`. `Draft::flags` sets message flags, like `IS_COMPONENTS_V2` for the new layout components. For a payload `Draft` can't express, `send_raw` posts hand-written JSON with files (voice messages use it).

## `BotCtx`: what every handler gets

`BotCtx` (`src/core/ctx.rs`) holds every shared service. Cloning it is cheap, since every field is a handle to something shared.

| Field | What it is |
|---|---|
| `http` | Discord's REST API (`twilight-http`): send, edit, delete, respond to interactions |
| `cache` | What the gateway told us about servers, channels, roles, members, users, emoji and presences (`twilight-cache-inmemory`, restricted to those 7 resource types). Messages, voice states, stage instances, and stickers aren't kept. |
| `gateway` | The gateway connections (`core/gateway.rs`): latency on the status picture, the bot's custom status, and which drops and reconnects are worth a warning |
| `application_id`, `commands` | The bot's application, and every feature's commands (for the dispatcher) |
| `db` | The SQLite database (see below) |
| `config` | `config.toml` |
| `ai` | The AI providers. `ctx.ai.chat()` gives the one to use for this answer (the fallback while the main one is down). Any feature can use it, not just chat. |
| `web` | A shared `reqwest` HTTP client for API calls, built from `util::http::client_builder`. Links from messages use `util::media::safe_client` instead. |
| `events` | Where `BotEvent`s are published (`ctx.publish(...)`) |
| `shutdown` | A `CancellationToken`, cancelled when the bot stops |
| `tasks` | A `TaskTracker`: tasks spawned on it are waited for at shutdown |
| `timers` | The background loops' timers, shown on the status picture |
| `features` | Every feature, in the order of `features::all()` |
| `bot_id`, `bot_name`, `app_owners`, `started_at` | The bot's own user ID and name, who owns its Discord application, and when it started |

Useful methods: `ctx.allows(feature, guild, channel)`, `ctx.allows_with_parent(feature, guild, channel, parent)`, and `ctx.allows_async(feature, guild, channel)` (the gate checks — `allows_with_parent` takes a thread's parent from an interaction payload, and `allows_async` resolves uncached/archived thread parents via Discord REST with memoization), `ctx.channel_name(guild, channel)` (a channel's or thread's name from the cache), `ctx.guild_ids()`, `ctx.guild_channels(guild)` and `ctx.guild_roles(guild)` (from the cache), `ctx.permissions_in(guild, user, roles, channel)` (what someone may do in a channel, worked out from the cache), `ctx.is_admin(user)` (listed in `admins`), `ctx.is_owner(user)` (owns the bot's Discord application), `ctx.can_admin(user)` (unified `Owner > Admin > User` check used by all admin actions), `ctx.set_status(text)` (the line under the bot's name), `ctx.publish(event)`.

## Config and gating

Secrets (tokens) live in `.env`. Everything else is in `config.toml`, explained line by line in `config.example.toml`. `src/core/config.rs` reads it.

Each feature has a `[features.<name>]` section. The core reads the gate keys from every section into a `Gate`: `enabled`, `guilds`, `deny_guilds`, `channels` and `deny_channels`. An empty list means no limit. `Gate::allows` checks the channel and its optional parent ID inline on the stack without allocating. The dispatcher checks the gate before calling a feature, so a feature never checks it for events. A thread counts as itself and as its parent channel: allowing a channel allows its threads, and denying either denies it. For interactions, the thread's parent channel is read from Discord's interaction payload before falling back to the cache, so archived or uncached threads cannot bypass `deny_channels`. Work not tied to a channel (a daily job per server) uses `gate.allows_guild(guild)`.

A feature reads its own keys into its own struct with `ctx.config.feature::<Settings>("name")`. The struct derives `serde::Deserialize` and `Default`, so a missing key takes its default.

Config mistakes warn instead of passing silently, and never stop the bot. They are posted once the log channel is up: a missing `config.toml`, a `[features.x]` section that matches no feature, a gate key typo like `enable` or `deny_channel`, and any key nothing reads (found with the `serde_ignored` crate). Memory splits its section over several structs, so it uses `feature_part` and checks the leftovers with `warn_unknown` itself.

## The database

One SQLite file (`vivy.db` by default) in WAL mode (`src/core/db.rs`), backed by one serialized writer connection and a round-robin pool of 3 read-only WAL reader connections (`READ_POOL_SIZE = 3`). Raw SQL, no ORM, through `rusqlite`.

`rusqlite` blocks while it works, which would stall the async code. `tokio-rusqlite` runs each connection on its own thread:

- **`ctx.db.call(...)`** runs writes (and read-your-own-writes transactions) on the single writer connection (`journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `cache_size = -64000`, `temp_store = MEMORY`, `mmap_size = 134217728`, `wal_autocheckpoint = 1000`, `PRAGMA optimize = 0x10002`, `busy_timeout = 5s`).
- **`ctx.db.read(...)`** runs read-only queries round-robin across the 3 WAL reader connections (`query_only = ON`, `cache_size = -32000`, `temp_store = MEMORY`, `mmap_size = 134217728`, `busy_timeout = 5s`), so concurrent reads proceed without queueing behind writes:

```rust
let pending: i64 = ctx.db.read(|conn| {
    Ok(conn.query_row("SELECT count(*) FROM reminders WHERE sent_at IS NULL", [], |row| row.get(0))?)
}).await?;
```

Inside either closure everything is ordinary synchronous Rust, and the connection is never held across an `.await`. Static SQL statements use `conn.prepare_cached(...)` across stores so repeated queries skip SQL re-parsing. Both `call` and `read` guard closures with `std::panic::catch_unwind` and record timings into `DbStats`: read/write counts, slow-query counts (`SLOW_QUERY_THRESHOLD = 100 ms`), and `p50`/`p95`/`max` millisecond percentiles over a 256-sample ring buffer (`LATENCY_RING_CAP = 256`). Keep closures short (a few queries, no slow work like hashing pictures or calling an API) so connections stay free. That's also why store functions are plain `fn`s taking `&Connection`: they are easy to test.

**Maintenance and compaction.** The hourly `DB maintenance` timer calls `Db::maintain(run_daily_optimize)`, running `PRAGMA wal_checkpoint(PASSIVE)`, `PRAGMA incremental_vacuum(512)` when `auto_vacuum = 2`, and `PRAGMA optimize` once per 24 hours. Owner `/dashboard → 👑 Bot Status` triggers `Db::checkpoint_and_vacuum_online` (`wal_checkpoint(TRUNCATE)` + full `incremental_vacuum` + `optimize`), and reads `Db::health_snapshot` (file/WAL/freelist/`DbStats` plus top-5 tables via `dbstat`, cached for 15 minutes). Running `vivy --compact-db` offline switches to `journal_mode = DELETE`, sets `page_size = 16384` and `auto_vacuum = INCREMENTAL`, runs `VACUUM`, and restores `WAL`. At graceful shutdown, `Db::shutdown` runs `PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);` on `self.writer`.

**Migrations** (`db::migrate`). Each feature returns a list of SQL strings from `migrations()`; entry `n` is version `n + 1`. The `schema_migrations` table remembers the newest version that ran per owner (`core`, `claude`, or a feature name), so each runs once, in a transaction. **Never edit a migration that has shipped**: add a new one to the end of the list. Each feature's tables start with its name (`reminders`, `wheel_bets`, `chat_turns`, `snail_links`).

Core tables, shared by everyone: `user_settings` (per-user timezone, read through `core::settings`), `bot_settings` (settings for the whole bot, so far owner mode, also through `core::settings`), `ai_spend` and `ai_spend_jobs` (see [ai.md](ai.md)). `claude_uploads`, `claude_url_cache`, and `claude_keep_warm` belong to Claude's migration owners.

For tests, `db::test_connection(owner, migrations)` gives an in-memory database with the core tables and one feature's tables.

## Background tasks and timers

A feature starts its loops in `start`, with `ctx.tasks.spawn(...)`, and stops them when `ctx.shutdown` is cancelled. A typical loop waits with `tokio::select!` on either the sleep or the shutdown token.

Every loop reports to the status picture's Timers box through `ctx.timers` (`src/core/timers.rs`): `add(name, every)` once, `running()` when it wakes up, and `sleeping(wait)` or `next_at(time)` before it sleeps again. New loops should do the same.

| Timer | Feature | Runs |
|---|---|---|
| Reminders | reminders | at the next reminder |
| Emoji descriptions | chat | daily |
| Memory upkeep | memory | hourly: reflection, mood checks, faces, banners, diary |
| Snail picture retries | snails | every 5 minutes |
| Status graphs | control_panel | every 15 minutes |
| DB maintenance | core (`src/main.rs`) | hourly (`Db::maintain` + `Ai::maintain_uploads`, daily `PRAGMA optimize`) |
| Chat cache warmth | core (`ai/claude/keep_warm.rs`) | before chat's hour-long Claude cache expires, only when Claude chats |
| Anthropic bill | core (`ai/spend.rs`) | hourly, only with `ANTHROPIC_ADMIN_KEY` |
| OpenAI bill | core (`ai/spend.rs`) | hourly, only with `OPENAI_ADMIN_KEY` |

## How features talk to each other

Since features never import each other, the core gives them four ways to work together:

- **Chat tools.** A feature lists functions in `tools()` and runs them in `run_tool`. Chat offers the model the tools of every feature allowed in that channel and sends each call back to the feature that owns it. A tool runs as the person who asked (`Asker`: user, server, channel, message), so it only sees what they can see and only changes their own things. A tool's error goes back to the model as the result, so it can fix its call. Example: reminders offers `create_reminder`; memory offers `memory` and `set_mood`; voice offers `send_voice_message`; drawing offers `draw_picture`; tinyfish offers `tinyfish_search` and `tinyfish_fetch`.
- **Chat context.** `chat_context` returns a few lines chat saves with the newest question. Memory uses it for the list of memory files and Vivy's mood. All features' texts go in one `<context>` block just before the question (`history::context_block`): reference first and question last is what Claude's and Gemini's guides advise, and the tag marks it as the bot's, not a person's. It sits in the question, not the system prompt, so the system prompt and earlier turns stay the same and the prompt cache keeps working.
- **Bot events.** `ctx.publish(BotEvent::...)` sends an event to every feature's `on_bot_event` (`src/core/events.rs`, a `tokio::sync::broadcast` channel). Reminders publishes `ReminderFired` (no listener yet); the wheel publishes `WheelRoundResolved` and `WheelRoundUndone` (which memory uses to log and retract entries in `/memories/server/movies-watched.md`); and all four games publish `GameFinished` (which memory logs into `/memories/server/game-highlights.md`).
- **The status picture.** `stats` and `panels` let each feature add its own numbers and text to the control panel without the control panel knowing about it. See [control-panel.md](features/control-panel.md).

## Logging

`tracing` everywhere: `info!`, `warn!`, `error!`. Because the dispatcher opens a span per handler, every line inside one already says which feature, server, channel and message it came from.

- **stdout** gets short readable lines (or JSON with `LOG_FORMAT=json`). `RUST_LOG` picks the level, for example `RUST_LOG=info,vivy::features::chat=debug`.
- **The systemd journal** gets the same short lines when the bot runs as a service (systemd sets `JOURNAL_STREAM` to the stream it gave stdout, and the bot checks it matches), but each starts with its level as a syslog prefix (`<3>` error, `<4>` warning, `<6>` info, `<7>` debug) instead of the time and level word. systemd takes the prefix off and keeps the level, so `journalctl -u vivy -f` colours errors red, warnings yellow and debug grey, adds its own time, and shows the rest as it is: `vivy[123]: chat::answer message{channel=2 message_id=3}: ran a chat tool tool="x"`. `journalctl -u vivy -p warning` keeps warnings and errors. A line with a newline in its message keeps the level on its first line only. The standalone daemons (`vivy-sandboxd`, `vivy-agyd`) share `util::telemetry::init_daemon_tracing()` for the same `<N>` journal prefix and `LOG_FORMAT=json` support.
- **Optional Sentry / GlitchTip (`src/util/telemetry.rs`)**: when `SENTRY_DSN` is non-empty, `init_sentry` + `sentry_layer` forward `ERROR` events as Sentry events, `WARN`/`INFO` as breadcrumbs, and chained panics (`std::panic::take_hook()`) across `vivy`, `vivy-sandboxd`, and `vivy-agyd`, running `scrub_secrets` in `before_send` to redact bearer/bot tokens, API keys, DSNs, URL userinfo, and secret env var values. When `SENTRY_DSN` is unset or empty, `init_sentry` and `sentry_layer` return `None` with zero threads or network overhead.
- **Correlation IDs**: `util::mujoco::run_script` creates a 16-char hex `req_id` span and sends `X-Request-Id` to the remote GPU worker; `sandbox_proto::RunRequest`/`WorkspaceRequest` and `agy_proto::AgyRunRequest` carry optional `request_id: Option<String>` (`#[serde(default)]`) logged in `vivy-sandboxd` / `vivy-agyd` spans and HTTP headers.
- **The log channel** (`[logging]` in config.toml) gets warnings and errors (or the level in `log_level`), with a link to the message that triggered them, posted every 5 seconds. The same line repeated is grouped as "×12". Lines with the target `"lifecycle"` (🟢 Started, 🔴 Shutting down) are always posted. Routine drops and reconnects stay on stdout; only many drops in an hour, a long time away, or a close for good reach the channel (see `Reconnects` in `core/gateway.rs`). This is part of the core, so it works with the control panel turned off.
- **Errors keep their cause.** Add `.context("what we were doing")` where an error happens, and the log reads "sending reminder 12: Missing Access" instead of only "Missing Access".

## Shared helpers (`util`)

| File | What it gives |
|---|---|
| `split.rs` | `split_message`: long text into Discord-sized parts, cut at Markdown boundaries by the `text-splitter` crate, never inside an emoji, with code blocks closed and reopened across parts (without mistaking inline triple-backticks like ```` ```code``` ```` for an unclosed fence) |
| `reply.rs` | `LiveReply`: a reply that can span several messages and change over time. `show(parts)` edits, sends or deletes messages until Discord matches. Chat streams answers through it. |
| `media.rs` | `ModelImage` (`mime` + `Arc<Vec<u8>>`), `find_media` (pictures and videos in attachments, embeds and links), `find_files` (other attachments), `load_for_model` / `load_for_model_with_layout` (download, validate image bytes, and turn into images a model reads), `load_small` (passes `Layout::for_kind_bounded` directly to `ffmpeg` for GIF/video grids without re-decoding in Rust), `shrink_image` (shared off-thread `spawn_blocking` JPEG downscaler used across Claude, OpenAI, and Gemini), `prepare_for_model` (caps tool/model images to `<= 1568 px` and `<= 3.5 MiB` via a zero-reencode fast path or `spawn_blocking` downscale), `ModelImage::data_url` (off-thread `spawn_blocking` base64 encoding above 64 KiB), `decode_bounded` (image decoding with 8192×8192 and 128 MiB limits, shared with snails), `preview_links` (the links Discord may preview: skips `<link>` ones, Discord `/channels/` jump links, and raw non-HTML file/API URLs) and `with_previews` (wait for late link previews), parallel `stage_discord_attachments_with` (`buffer_unordered(4)`), and `safe_client` / `check_url`, which refuse local and private addresses so a link can't reach the server's own network; `png_link` turns a Discord profile picture link into a PNG of a given size; `load_still` downloads a picture from a plain link (its type read from its bytes, including HEIC/HEIF/AVIF, a GIF's first frame) |
| `people.rs` | Cache-first Discord member lookup and avatar resolution (`profile_picture_cached`, `find_member_cached`, reading `ctx.cache.member`/`ctx.cache.user` before Discord REST fallback) shared by chat and drawing |
| `mujoco.rs` | Typed `RemoteRunRequest`/`RemoteRunResponse`/`RemoteHealthResponse`/`RemoteWorkerStats` client for MuJoCo & Media Studio GPU offload (`VVW1` streamed binary `POST /run-bin` with explicit `Content-Length` and automatic `GET /health` `"binary_protocol"` negotiation + legacy `POST /run` fallback, `X-Request-Id` correlation IDs, `+15s` remote HTTP timeout margin, `spawn_blocking` JSON/base64 offload for legacy `/run`, and singleflight `HEALTH_CACHE` with 15 s online TTL / 30 s offline backoff / 1.2 s probe timeout plus `remote_health_fresh()` / `remote_stats_fresh()`) |
| `sandbox_proto.rs`, `sandbox.rs` | Framed Unix-socket wire protocol and client for `vivy-sandboxd` (`RunRequest`, `DaemonRequest::RunTts(TtsJob)` for trusted warm Kokoro synthesis, `WorkspaceRequest` with backward-compatible `request_id: Option<String>`, `InputSource::Bytes` zero-temp-file staging, SSRF IP/CIDR checks, streaming I/O). `vivy-sandboxd` caches per-workspace `used_bytes`, keeps a `--network=none` Kokoro worker (`warm_kokoro = true`) and ephemeral Python pool (`warm_pool_size = 1`) warm until `warm_idle_secs = 900` (from `[sandbox]` in `config.toml` / `VIVY_SANDBOX_WARM_*` env vars), and runs `/opt/venv` with precompiled `.pyc` bytecode and system `ffmpeg`. |
| `agy_proto.rs`, `agy.rs` | Framed Unix-socket wire protocol and client for `vivy-agyd` (`AgyRunRequest` with backward-compatible `request_id: Option<String>` and `X-Request-Id` propagation) |
| `telemetry.rs` | Self-contained optional Sentry/GlitchTip telemetry (`init_sentry`, `sentry_layer`, `scrub_secrets`) and `init_daemon_tracing()` shared by `vivy`, `vivy-sandboxd`, and `vivy-agyd` |
| `frames.rs` | `frame_grids` with `Layout::for_kind` and `Layout::for_kind_bounded`: one ffmpeg run turns a GIF or video into a few grid pictures of its frames, and `to_png` converts still formats like HEIC/AVIF/BMP/TIFF to PNG (capped at 4096 px per side without upscaling). At most 2 files go through ffmpeg at once (`MAX_RUNS`); the rest wait their turn. A GIF ffmpeg can't read falls back to its first frame, decoded by `media.rs`. |
| `svg.rs` | Drawing pictures as SVG and turning them into PNG with `resvg`, with the Inter font built in, plus the parts both pictures draw, like the rounded `pill` label. The wheel and the status picture use it. |
| `discord.rs` | The Discord helpers every feature uses: `Draft` (see above), `send_raw`, `get_messages` with `Page::Newest`/`Before`/`After`, `get_message`, `get_member`, `get_channel`, `react` (takes `"👍"` or `"<:name:id>"`), `start_typing` (keeps typing until dropped), buttons, menus, modals, `message_link`, `created_at` (an ID's time), `error_code`/`error_status` (Discord's error code or HTTP status from an error), and `test_message` for tests |
| `message_links.rs` | Discord message links: `parse_link`, `find_message_links`, `can_read` (which channels Vivy may read for an asker: this DM, or any channel of the asker's server that `[features.chat]` gating doesn't turn off, whether or not the asker can see it) and `linked_message` (the message a link points to, if `can_read` allows it). Chat (`get_message`, links in a question, search, `look_back`) and drawing use them. |
| `search.rs` | `search`: Discord's message search (`GET /guilds/{id}/messages/search`, which Twilight doesn't have yet) with every filter of the API in `Search` (content and slop, channels, authors and author types, mentions, roles, @everyone, replies, pinned, has, embed types and providers, link sites, attachment names and extensions, min/max ID, sort, limit, offset, NSFW; chat's tool offers all but slop, @everyone, and embed types and providers, to keep its description short, and always includes NSFW channels). It waits and tries again on 202 (still indexing) and 429 (too fast), honouring JSON `retry_after` and the `Retry-After` header without sleeping after the final failed attempt, fails on invalid 200 JSON instead of returning empty results, and fills in `guild_id` on returned messages. `snowflake_at` turns a time into a message ID. The results cover everything the bot can read, so callers filter them. Chat's `search_messages` and the Hunger Games' last words use it. |
| `http.rs` | `client_builder`: the user agent and timeouts every HTTP client starts from |
| `text.rs` | Text from text-file attachments and embeds, plus XML trust-boundary tag escaping (`break_boundary_tags`) and one-line label sanitization (`sanitize_label`) for chat |
| `mod.rs` | `shorten`: cut text to a number of characters, ending in "…"; `env_key`: a key from `.env`, `None` when missing or empty; `month_start`: where this month's limits start counting |

## Importing from voltgpt

At the cutover, voltgpt's reminders and running wheel game were copied once from its database (`old.db`). That code was removed in #144 once the imports were confirmed; core migration 5 drops its `legacy_imports` table.

## Adding a feature

Say a feature called `quotes`:

1. Make `src/features/quotes/mod.rs` with a struct that implements `Feature`:

   ```rust
   use async_trait::async_trait;
   use crate::core::{BotCtx, Feature, Mention, Result};
   use crate::util::discord::{Draft, Message};

   pub struct Quotes;

   #[async_trait]
   impl Feature for Quotes {
       fn name(&self) -> &'static str {
           "quotes"
       }

       fn mention_prefixes(&self) -> &'static [&'static str] {
           &["quote"]
       }

       async fn on_mention(&self, ctx: &BotCtx, msg: &Message, rest: &str) -> Result<Mention> {
           Draft::new()
               .content(format!("Saved: {rest}"))
               .reply_to(msg.id)
               .send(&ctx.http, msg.channel_id)
               .await?;
           Ok(Mention::Handled)
       }
   }
   ```

2. Add `mod quotes;` and `Arc::new(quotes::Quotes)` to `src/features/mod.rs`. Put it before chat, which goes last.
3. Fill in only what it needs: tables in `migrations()` (SQL in a `store.rs`), commands in a `commands.rs`, tools in a `tools.rs`, a loop in `start`.
4. If it has settings, add a `[features.quotes]` section to `config.example.toml` and read it with `ctx.config.feature::<Settings>("quotes")`.
5. Give it a page under `docs/features/` and a row in [feature-map.md](feature-map.md).

Nothing else changes: the dispatcher, chat and the control panel find it through the trait.

## Windows GPU Worker (`worker/`, `vivy-worker 0.3.2`)

`worker/` (`vivy-worker`) is a standalone `std`-only Rust crate (zero `tokio` async runtime) running on Windows (with full cross-platform compilation/tests on Linux and macOS). Its HTTP server lives under `worker/src/server/`:

- `mod.rs`: blocking `TcpListener::accept()` loop (`serve_loop`) with loopback connect wake-up on shutdown (`wake_server`), route dispatch (`GET /health`, `POST /run`, `POST /run-bin`, `404`), and end-to-end HTTP integration tests.
- `state.rs`: `WorkerState` (with monotonic `state_rev` and `config_rev` counters driving zero-thrash tray UI delta pushes), `WorkerPhase`, `RenderMetrics` (rolling 128-sample latency ring buffer for `p50`/`p95`/`max` ms plus `active`/`queued`/`completed`/`failed`/`timed_out`/`rejected` counters and `uptime_secs`), bounded `RenderQueue` (`max_queue = 2`, 8 s wait timeout, returning fast `503` on saturation/draining/paused), and `begin_drain` (`draining` flag + `Condvar` waiting for active renders on quit, restart, and auto-update).
- `http.rs`: Bounded HTTP/1.1 header, body, and `Transfer-Encoding: chunked` readers, constant-time Bearer auth (`subtle`), pre-queue `validate_body_headers` (`MAX_BODY_BYTES` on `/run`) and `validate_bin_body_headers` (`MAX_BIN_BODY_BYTES = 600 MiB` with explicit `Content-Length` and chunked rejection on `/run-bin`), `X-Request-Id` sanitization/echoing, and JSON response framing.
- `health.rs`: Backward-compatible `GET /health` responses (`ready`, `paused`, `draining`, `bootstrapping`, `error`) advertising `"binary_protocol": true`, `version`, `uptime_secs`, off-UI pre-warmed `detect_gpu_name()`, queue/error counts, `latency_ms`, `recent_jobs`, and `hot_pool_stats`.
- `run.rs`: `[req=<id>]` job execution for both JSON `POST /run` and streamed binary `POST /run-bin` (`VVW1` frame streaming input/output files directly between socket and disk with 64 KiB buffers), bounded concurrent stdin/stdout/stderr pipe handling for cold subprocesses, and shutdown-aware process-tree termination.
- `startup.rs` & `ui/`: `OnceLock<AtomicBool>` cached Windows Registry `run_on_startup` state, `state_rev`/`config_rev`-gated `UiPushPayload` snapshots, incremental `.log-row` DOM appends (`applyLogDelta`), and visibility-gated `tickActiveJobs` in `worker/src/ui/assets/app.js`.

## Testing

`cargo test` runs every test; none needs Discord or an API key. Pure functions have unit tests next to them (`#[cfg(test)] mod tests` at the bottom of a file). Store functions are tested on `db::test_connection`. Whole-repo smoke tests in `src/main.rs` check `config.example.toml` against every feature's `Settings` struct (zero unknown keys or warnings) and apply all owners' migrations (`core`, `claude`, `claude_keep_warm`, and every feature) onto one in-memory SQLite database. Integration test suites under `tests/` exercise three additional layers against `src/lib.rs`: seeded property-based invariant tests (`tests/property_invariants.rs`, configurable via `PROPTEST_CASES` and `PROPTEST_SEED`), multi-task SQLite/in-memory concurrency stress tests (`tests/concurrency_stress.rs`), and end-to-end mock-HTTP AI provider and Discord dispatcher/feature tests (`tests/integration_ai.rs`, `tests/integration_discord.rs`). One test is `#[ignore]`d because it's a simulation rather than a check: `wheel::sim::compare_rules`, run it with `cargo test compare_rules -- --ignored --nocapture`. `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` keep the style; `.github/workflows/ci.yml` runs formatting, clippy, and tests on pushes and pull requests to `main`, plus a parallel `python-check` job configured by `pyproject.toml` (`ruff check`, `mypy`, and `pytest -v tests/python/` using synthetic/stubbed fixtures with zero GPU or model downloads). `worker/` is verified independently with `cargo fmt`, `clippy`, and `cargo test --manifest-path worker/Cargo.toml` (and on Windows via `.github/workflows/worker-windows.yml`).

## Where to start reading

A path through the code for learning it, from small to large:

1. `src/features/mod.rs` and `src/core/feature.rs`: the list and the trait.
2. `src/core/dispatcher.rs`: how a message finds its feature. `route_mention` is a pure function with tests at the bottom.
3. `src/features/reminders/`: the smallest full feature. `parse.rs` (a grammar built from small `winnow` parsers, with many tests), `store.rs` (SQL), `scheduler.rs` (one background task that sleeps until the next reminder), `mod.rs` (wiring).
4. `src/core/db.rs`: migrations in 30 lines.
5. `src/features/wheel/ledger.rs`: all the game's money rules as one pure function.
6. `src/util/split.rs` and `src/util/reply.rs`: sending long messages.
7. `src/ai/mod.rs`, then `src/features/chat/answer.rs`: one chat answer from start to end.

## Crates

| Crate | Used for |
|---|---|
| `twilight-gateway`, `twilight-http`, `twilight-model` | Discord: the gateway connections, the REST API, and the types of everything Discord sends |
| `twilight-cache-inmemory` | Remembering servers, channels, roles, members and presences from the gateway, and working out permissions |
| `twilight-interactions` | Slash commands as Rust types: one struct both describes a command and reads its options |
| `twilight-util` | Builders for embeds, buttons and menus, and ID timestamps |
| `twilight-validate` (tests only) | Checking every command against Discord's rules |
| `tokio`, `tokio-util` | The async runtime; `CancellationToken` and `TaskTracker` |
| `rusqlite`, `tokio-rusqlite` | SQLite, on its own thread |
| `reqwest` | HTTP: the AI APIs, ElevenLabs, downloads |
| `serde`, `serde_json`, `toml`, `serde_ignored` | JSON and config, and finding unread config keys |
| `anyhow` | Errors with a chain of causes |
| `tracing`, `tracing-subscriber`, `tracing-log` | Logging; `tracing-log` passes on lines from crates that log with `log` instead |
| `sentry`, `sentry-tracing` | Optional error/breadcrumb telemetry when `SENTRY_DSN` is set (`rustls`/`reqwest`, zero `native-tls`, disabled when unset) |
| `chrono`, `chrono-tz` | Times and timezones |
| `winnow` | The reminder time grammar |
| `text-splitter` | Splitting long messages |
| `resvg`, `skrifa` | Drawing SVG pictures as PNG, and reading fonts |
| `image`, `image_hasher` | Decoding, cropping and scaling pictures (snails, faces), and fingerprinting them (snails) |
| `zstd` | Compressing and decompressing Snails' 80 crop hashes in `snail_picture_crops` |
| `sysinfo` | Memory use on the status picture |
| `dotenvy` | Loading `.env` |
| `fastrand` | Dice rolls, like whether Vivy chimes in |
| `tempfile` | Temporary files for ffmpeg |

Twilight has more crates we don't use yet. `twilight-standby` waits for a specific event ("the next message from this user in this channel", "the next press of this button") as a future, which would suit games that wait for players' answers.
