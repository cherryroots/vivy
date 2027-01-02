# Vivy

Vivy is a Discord bot written in Rust: a chat companion with her own memory, moods and voice, plus reminders, a movie night betting game and repost detection. It is a rewrite of [voltgpt](https://github.com/cherryroots/voltgpt), the older Go bot, ported one feature at a time.

The code aims to be:

- **Event driven.** Each feature is its own module that listens to the Discord events it cares about, with guards deciding when it runs. Features never import each other.
- **Provider agnostic.** AI chat sits behind one trait, so Claude, OpenAI or Gemini can be swapped in.
- **Simple and readable.** Easy to study for someone learning Rust.

Built with [Twilight](https://github.com/twilight-rs/twilight) for Discord, [tokio](https://tokio.rs), and one SQLite file. [`docs/feature-map.md`](docs/feature-map.md) is the overview of every feature and what's next, [`docs/architecture.md`](docs/architecture.md) explains how the code fits together, and `docs/features/` has a page per feature.

## Features

Every feature has a section in `config.toml` and can be turned off or limited to some servers or channels. `config.example.toml` explains every setting.

### Chat

@-mention Vivy to talk to her; replying to one of her answers continues the conversation. `provider` under `[ai]` picks Claude, OpenAI or Gemini, and `fallback` names a backup that takes over when the main one is out of credit (tried again a day later) or down (an hour later).

- **Tools:** web search and web pages, code in a sandbox that keeps its files per channel (on Claude, with Anthropic's skills for spreadsheets, documents, slides and PDFs), attached files (on Gemini also videos, YouTube links, and Word, PowerPoint and Excel files), message search, pins and server events. Ask for a poll ("@Vivy make a poll for movie night, Friday or Saturday") and she posts a real Discord poll.
- **Gemini:** Gemini 4 Neon answers (thinking at `high`), and the cheaper Gemini Helium does chime-ins, emoji descriptions and the Apps menu helpers. A stored starter conversation keeps the system prompt and tools in Gemini's cache, and all her tools but `memory` are sent as names only until she needs one (`defer_tools`), which keeps each request small.
- **Controls:** ❌ under an answer stops or deletes it, 🔁 asks again. Only the person who asked can use them.
- **Apps menu:** right-click a message, then Apps: **Explain this**, **Translate this** (into your Discord language), **Check Snail**, **Media Studio**, and **Detect AI**. Only you see the answer (with a button to share if you want).
- **Chime-ins:** now and then (5% of messages, then a half-hour cooldown per channel) she reads the last 15 messages to learn from them, and 40% of those times she reacts to the last one with an emoji. She never posts a message nobody asked for.
- **Her blocklist:** she decides herself who she's cold to (mostly people who ask her to leave them alone), and picks what each loses: chime-ins on their messages, real answers (a mention gets a curt reply from the cheap model instead), or the Apps menu helpers. Admins can add people for good with `ai_blocklist` in `config.toml`. Games and reminders still work for them.
- **Her owner:** whoever owns the bot's Discord application (or accepted team members if team-owned) gets live `owner="true"` authority on mentions, including editing/deleting `/memories/vivy/*`, accessing owner-only `/dashboard` controls, and invoking `antigravity_task`.
- **Cost:** each provider's spend (Claude, OpenAI, Gemini) is tracked per month and per job, against its own `monthly_budget`, with warnings in the log channel at 80% and 100%. Optional Admin keys (Anthropic's and OpenAI's) read the real bills; read the caution in `.env.example` first. Gemini's is estimated from its list prices. Jobs nobody waits on (her mood, the daily reflection, the diary) run at half price: Claude's Message Batches API, the flex tier on OpenAI and Gemini.

### Memory and personality

Vivy keeps notes between conversations in a folder per server (and a private one per person in DMs): a file per person and topic under `/memories/users/<id>/`, server notes like `channels.md` and `culture.md`, and notes about herself under `/memories/vivy/`, so she grows her own personality with each server. A person's own word about themselves overrules what others said.

- Open `/dashboard` (Memory tab) to browse, edit, download, or delete what she saved about you, or forget everything about you; admins can edit or delete server and user notes there, while `/memories/vivy/*` and the memory root stay owner-only in guilds.
- Once a day she tidies each server's notes (the ones that changed, plus a slice of older ones she rereads, checking doubtful notes against what people really wrote) and updates her notes about herself. Once a week she writes a diary entry and posts it in `diary_channels`.
- Her mood sets her Discord status, and optionally her avatar (`faces_dir`), her nickname emoji (`nickname`) and the tone of her answers. Her banner follows the time of day (`banners_dir`).
- She learns the server's custom emoji and uses them like a regular.

### Voice messages

With an ElevenLabs key, Vivy can answer with a Discord voice message in her own voice. `monthly_characters` under `[features.voice]` caps the use.

### Web search with TinyFish

With a TinyFish key, Vivy can also search the web and read whole pages with TinyFish, with every chat provider. It reaches sites the providers' own web tools often can't, like Reddit. It's free up to 12,000 searches and 1,000 pages a day. `[features.tinyfish]` sets how many results and how much of each page she reads.

### Drawing

With `OPENAI_TOKEN` set, Vivy can draw pictures with GPT Image 2.6 (whichever provider chats), or change a picture someone posts or replies to. `monthly_pictures` under `[features.drawing]` caps the use (and `per_user_monthly_pictures` each person's share), and each picture's cost counts toward OpenAI's spend.

### Music

With `GEMINI_API_KEY` set (paid tier), Vivy can compose and iteratively edit 48 kHz stereo songs (~45 s to 5 min) with Google's Lyria 4 (`generate_music` chat tool, whichever provider chats), including multi-turn inpainting/outpainting/stem/lyric edits and purely instrumental MP3/WAV audio references. `monthly_songs` and `per_user_monthly_songs` under `[features.music]` cap usage, and each successful track ($0.10) counts toward Gemini's spend.

### Reminders

`@Vivy remind me in 2h30m to …`, `in an hour and a half`, `at 16:30 CET`, `tomorrow evening`, `tonight`, `this friday`, `next week`, `on the 15th`, `march 3` or `on 2026-12-24 at noon`, or on repeat: `every day at 9:00`, `every weekday at 8:30`, `every monday`, `every other week`, `every 2 hours`, `daily`. The reply has a Cancel button, `/dashboard` lists/edits/deletes them (deleting a recurring one stops it), `/timezone` (or the Dashboard Timezone tab) sets your zone, and delivered reminders have snooze buttons (10 minutes, an hour, or a time you type).

### Movie wheel

voltgpt's betting game for movie night. `/wheel status` shows the round as a picture with buttons to claim, bet, set the winner, and open the admin panel, and `/wheel history` plots season balances. New seasons default to **Pool** rules (sealed single-pick bets capped at half a player's money per round, with bets and taxes pooled and split by stake among winners), while **Classic** seasons allow open bets up to 100% across `ceil(options / 2)` options paying `amount × (options - 1)`. Admins use `/wheel admin` (or the ⚙️ Admin button / `/dashboard`) to manage players, edit movies (individually or in bulk), edit round bets, and start a new season. The Help button explains the rules.

### Snail detection

Links and pictures are remembered as they're posted. Right-click a message, then Apps, then **Check Snail** to see who posted it first. `/snails` shows the server's top snailers (This Week / All Time / Recent); admins can start or pause history backfill, retry failed downloads, and reset the leaderboard in `/dashboard` (Snails Backfill tab).

### AI image detection

Right-click any message with images, then Apps, then **Detect AI** (`[features.ai_detect]`) to inspect raw image bytes for local C2PA/EXIF/PNG provenance metadata, optional Sightengine pixel-level AI scores (`SIGHTENGINE_API_USER` / `SIGHTENGINE_API_SECRET`), and optional Google Cloud Vertex AI Verify AI (`ai-content-detection:detectContent`, via `VERTEX_VERIFY_AI_PROJECT` or `VERTEX_VERIFY_AI_URL` + `VERTEX_VERIFY_AI_TOKEN`, allowlist-gated and hidden from messages unless configured). Results are private with a requester-only **📢 Share to Channel** button.

### Games (`/games`)

- **Who said it?** (`/games whosaidit`): digs up old messages from the channel (or another one, or the whole server), and everyone races to press the button of who wrote each one. Faster right answers score more, and Vivy posts the scores at the end.
- **Hunger Games** (`/games hungergames`): opens the Reaping where the host picks tributes and anyone can volunteer. Vivy, as the Gamemaker, writes each round (with OpenAI by default, on its free daily tokens, whichever provider chats) of a battle royale set in the server's own channels, with real past messages as fallen tributes' last words, optional memory callbacks, Gamemaker voice messages, and arena maps/victory art.
- **Connect 4** (`/games connect4`): 7×6 Components V2 board game against Vivy's alpha-beta AI (Easy / Medium / Hard) or 1v1 PvP.
- **3D Physics Jenga** (`/games jenga`): 12-layer MuJoCo 3D wooden tower played solo or 1v1 with row/slot controls, camera rotation, and MP4 pull/collapse replays.
- **Unified Leaderboard** (`/games leaderboard`): 5-tab Components V2 leaderboard covering Hunger Games, Connect 4, Jenga, Who Said It?, and personal My Stats (with admin reset).

### Routines, Cards, Physics, Media Studio, Sandbox, Dashboard & Help

- **Routines (`[features.routines]`)**: proactive scheduled one-off or recurring agent tasks with SSRF-guarded HTTP/RSS/Atom change watching, quiet `NO_NOTIFY` mode, daily budgets, and `/dashboard` management.
- **Interactive Cards (`[features.cards]`)**: persistent Discord Components V2 polls, RSVPs, checklists, counters, reveal/paged cards, and team lobbies managed via chat tools and `/dashboard`.
- **Physics (`[features.physics]`)**: headless 3D MuJoCo simulations (`simulate_physics`) and 3D physics dice tray (`/roll`, `roll_physics_dice`), running locally or offloaded to `vivy-worker`.
- **Media Studio (`[features.media_studio]`)**: right-click `Apps → Media Studio` for private GIF, trim, speed, caption, audio DSP, visualizer, Kokoro TTS read-aloud, transcription, and auto-subtitle edits.
- **Sandbox & Static Pages (`[features.sandbox]`, `[sandbox]`, `[pages]`)**: hardened gVisor execution (`sandbox_run`), persistent `/workspace` browsing (`sandbox_workspace` + admin `/dashboard` tab), and `pages.kirei.moe` static publishing (`publish_page` + Pages `/dashboard` tab).
- **Antigravity Worker (`[features.antigravity]`)**: owner-only `antigravity_task` delegation to `vivy-agyd` for multi-step coding, research, and static page builds.
- **Dashboard & Help (`/dashboard`, `/help`)**: unified ephemeral Components V2 hub aggregating personal, admin, and owner tabs across enabled features, plus an interactive channel- and role-aware command/tool directory.

### Control panel

A status picture in a channel of your choice, refreshed every minute: uptime, version, the AI provider and its spend, Vivy's mood, per-feature stats and graphs. Warnings, errors and start and stop notices go to a log channel.

## Setup

### 1. Create the Discord application

1. Create an application at <https://discord.com/developers/applications> and add a bot to it.
2. Under **Bot**, turn on the **Presence Intent** and the **Message Content Intent**, and copy the token. Without them the bot can't connect.
3. Invite the bot with the `bot` and `applications.commands` scopes and these permissions: View Channels, Send Messages, Send Messages in Threads, Embed Links, Attach Files, Read Message History, Add Reactions, Create Polls, Manage Messages (to take people's ❌ and 🔁 reactions off chat answers again). Add Change Nickname if you use `nickname`, and Send Voice Messages if you use voice.
4. Create two private channels for the control panel, for example `#bot-logs` and `#bot-status`, add the bot to both (it can't post in a private channel it isn't a member of), and copy their IDs (turn on Developer Mode in Discord, then right-click the channel).

### 2. Build

You need [Rust](https://rustup.rs) (stable) and `ffmpeg`. For emoji and unusual letters in the pictures, also install `fonts-noto-color-emoji` and `fonts-noto-core`.

```bash
git clone https://github.com/cherryroots/Vivy.git
cd Vivy
cargo build --release                 # production binary (use `--profile fast-test` for fast incremental dev builds)
```

To compact `vivy.db` offline (`page_size = 16384`, `auto_vacuum = INCREMENTAL`, zero freelist), stop the bot and run `./target/release/vivy --compact-db`.

### 3. Install

```bash
sudo useradd --system --home /opt/vivy --shell /usr/sbin/nologin vivy
sudo mkdir -p /opt/vivy
sudo cp target/release/vivy /opt/vivy/
sudo cp config.example.toml /opt/vivy/config.toml
sudo cp .env.example /opt/vivy/.env
sudo chown -R vivy:vivy /opt/vivy
sudo chmod 600 /opt/vivy/.env
```

Then fill in the two files:

- `.env` holds the secrets and optional runtime overrides: `DISCORD_TOKEN`, plus `ANTHROPIC_API_KEY`, `OPENAI_TOKEN` and/or `GEMINI_API_KEY` for whichever providers `[ai]` names (`OPENAI_TOKEN` also turns on drawing; `GEMINI_API_KEY` also turns on Lyria 4 music generation), and optionally `ELEVENLABS_API_KEY`, `TINYFISH_API_KEY`, `SIGHTENGINE_API_USER` / `SIGHTENGINE_API_SECRET`, `VERTEX_VERIFY_AI_PROJECT` / `VERTEX_VERIFY_AI_URL` / `VERTEX_VERIFY_AI_TOKEN`, the two admin keys, `OPENAI_BASE`, `LOG_FORMAT`, `SENTRY_DSN` / `SENTRY_ENVIRONMENT` / `SENTRY_TRACES_SAMPLE_RATE`, `VIVY_MUJOCO_PYTHON` / `VIVY_MUJOCO_REMOTE_URL` / `VIVY_MUJOCO_REMOTE_TOKEN`, and `VIVY_AGY_TOKEN` (see `.env.example`).
- `config.toml` holds everything else: your user ID in `admins`, the log and status channel IDs, and per-feature settings.

### 4. Run with systemd

```bash
sudo cp deploy/vivy.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now vivy
```

`systemctl status vivy` shows whether it's running and `journalctl -u vivy -f` follows the logs. Set `RUST_LOG` in the service file to change the log level, for example `RUST_LOG=info,vivy::features::chat=debug`. The database, `vivy.db`, is created on the first start, and migrations run automatically. `deploy/vivy.service` runs with `UMask=0077` (so `vivy.db` stays private to the `vivy` user), `TimeoutStopSec=20`, and standard systemd sandboxing while keeping `/opt/vivy` (plus optional `-/run/vivy-sandbox`, `-/run/vivy-agy`, and `-/var/www/vivy-pages`) writable; `/opt/vivy/vivy` and `/opt/vivy/config.toml` can stay `root:vivy` read-only or `vivy:vivy`.

**Any other way works too.** Every file the bot uses (`.env`, `config.toml`, `vivy.db`, `faces_dir`, `banners_dir`) is found relative to the folder it runs in, so you can also skip the install and run `./target/release/vivy` straight from the repo folder, in `tmux`, or however you like. `VIVY_CONFIG` points at a config file somewhere else.

If you run it from the repo folder, make the files there and keep the secrets private:

```bash
cp .env.example .env
cp config.example.toml config.toml
chmod 600 .env
```

### Updating

```bash
git pull
cargo build --release
sudo install -o vivy -g vivy target/release/vivy /opt/vivy/vivy
sudo systemctl restart vivy
```

When running from the repo folder, just rebuild and restart the bot.
