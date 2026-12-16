# Help (`/help` & `/dashboard`)

Interactive **Discord Components V2** command browser that lists every command category enabled in the current server or channel, tailored to the caller's role (**user**, **admin**, or **owner**).

## Commands

- `/help [category]` — opens an ephemeral overview card listing every available command category (with autocomplete to jump straight to a category) and a quick **🎛️ Open Dashboard** button when `/dashboard` is enabled.
- `/dashboard [section]` — opens the unified Components V2 hub; its `section:` autocomplete uses synchronous `Feature::dashboard_tabs` discovery (`collect_tabs`) gated by role and channel permissions (`allows_with_parent_async`) so suggestions respond instantly with zero SQLite queries, disk scans, or sandbox daemon RPCs.
- Also embedded directly as the **❓ Help** tab inside `/dashboard`.

## How it works

1. **Dynamic discovery**: `/help` reads registered slash commands, subcommands, option names (`<required>` / `[optional]`), and right-click message App commands directly from the bot's command registry (`BotCtx::commands`), so newly added commands appear automatically.
2. **Role, channel & DM aware**: Categories and commands are filtered using the current channel's `[features.<name>]` gates (including thread parent checks), DM context rules, and caller role — regular users don't see admin-only commands (`/wheel admin`) or owner-only chat tools (`Antigravity Subagent`), while admins and the bot owner see the commands and tips relevant to them.
3. **Interactive menu navigation**:
   - Selecting any category in the dropdown updates the card in-place to show every slash command, subcommand, right-click App command, and usage tip for that category.
   - A **🏠 All Categories** button (and the **🏠 All Categories (Overview)** menu option) returns to the category list in one click.
   - When `chat` is enabled, an **✨ Ask Vivy (Chat Tools)** category also summarizes every enabled tool-providing feature you can trigger by mentioning `@Vivy` (Server Search/Polls/Info, Interactive Cards, Code Sandbox & Live Pages, Drawing, Music, Voice Messages, 3D Physics & Dice, Routines, Reminders, Movie Wheel, Game Leaderboards, Snail Leaderboard, Memory & Recall, Web & Reddit Search, and owner-only Antigravity).

## Configuration

Controlled by the standard `[features.help]` gate in `config.toml` (`enabled = true` by default).
