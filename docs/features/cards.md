# Interactive Cards (`cards`)

Vivy can post live, interactive **Discord Components V2** cards directly into a channel when asked in chat — polls, event RSVPs, claimable checklists, live counters/scoreboards, spoiler/paged reveal cards, and team/role lobbies — backed by SQLite so every card keeps working across restarts.

## Card types

### 1. Poll (`kind = "poll"`)
- 2 to 8 choices, displayed with Unicode progress bars (`████████░░ 67% (4)`) and voter names.
- **Single-choice** (default): clicking an option replaces your previous vote; clicking your current choice un-votes it.
- **Multi-select** (`multi_select = true`): each option toggles independently, and percentages divide by **unique voters** so option shares reflect the fraction of voters who picked each choice.
- **Anonymous** (`anonymous = true`): voter names are hidden on the card while vote counts and bars still update live.
- Option buttons wrap cleanly across ActionRows of up to 4 buttons each, with a `🔒 Close` button on the footer row.

### 2. Event RSVP (`kind = "rsvp"`)
- Fixed options: `✅ Going`, `❔ Maybe`, and `❌ Can't make it` (single-choice toggle; clicking your active choice clears your RSVP).
- Optional **capacity cap** (`capacity`): limits how many people can mark **Going**. When full, the **Going** button switches to muted Secondary styling (`Going (Full)`), new **Going** clicks receive an ephemeral notice, while **Maybe**, **Can't make it**, and un-RSVPing remain available.
- Grouped attendee lists update live on the card.

### 3. Checklist (`kind = "checklist"`)
- 1 to 10 claimable items (`✅ **Snacks** — Cherry`, `⬜ **Drinks** — *unclaimed*).
- Clicking an unclaimed item claims it; clicking your own claimed item unclaims it.
- Items claimed by someone else are protected with an ephemeral message, except the card's creator or a bot admin (`admins` in `config.toml`) can click to release them.

### 4. Counter / Scoreboard (`kind = "counter"`)
- 1 to 6 labeled live counters (`−1` / `+1` buttons using true minus U+2212; 1 counter per row for ≤ 3 counters, relative bars when 2+ counters are present, and last updater display).
- Includes a `🔄 Reset` button (creator or bot admin only) to zero all counts.

### 5. Spoiler / Paged Reveal (`kind = "reveal"`)
- **1 entry:** acts as a spoiler/trivia card — shows `title` and `description` first, with a `👁️ Reveal` / `🙈 Hide` public toggle and an ephemeral `🔍 Peek` button so individuals can peek without spoiling the channel.
- **2 to 12 entries** (up to 1,800 chars each): acts as a multi-page guide or walkthrough with `◀️ Prev` and `Next ▶️` navigation buttons, plus a quick-jump select menu on decks with 6–12 pages.

### 6. Teams / Role Lobby (`kind = "teams"`)
- 2 to 8 named teams or roles (e.g., Red/Blue or Tank/Healer/DPS).
- Single-team by default (clicking another team switches you cleanly; clicking your current team leaves it), or `multi_select = true` for multi-role signup.
- Optional **per-group capacity** (`capacity`): enforces max members per team/role atomically.

### Closing, reopening & dashboard management
- Pressing **🔒 Close** on the card (or asking Vivy to close it via `close_interactive_card`) locks the card; `reopen_interactive_card` re-enables voting/signups on a closed card.
- Only the card's creator or a bot admin can close or reopen a card (works across channels within the same server).
- Closed cards switch to a muted gray accent, disable all buttons, and display a `🔒 Closed` final tally banner.
- **`/dashboard` → `🃏 Cards`**: browse open and closed cards in the server (or DM) with jump links and quick Close / Reopen controls.

## Chat tools

- `create_interactive_card` — posts a `poll`, `rsvp`, `checklist`, `counter`, `reveal`, or `teams` card directly into the current channel and returns its numeric card ID and link (noting any ignored inapplicable parameters).
- `list_interactive_cards` — lists recent open/closed interactive cards in the server (or DM) with IDs, titles, statuses, and jump links (also available to background routines).
- `close_interactive_card` — closes an existing card by `card_id` across the server (creator or bot admin only) and updates its live Discord message to the closed state.
- `reopen_interactive_card` — reopens a closed card by `card_id` across the server (creator or bot admin only) and restores its interactive buttons.

## Persistence

Two SQLite tables (migrations 1–2):

- `cards_cards`: card metadata, options JSON, mutable `state_json` (counter values / active page / spoiler reveal flag), flags (`multi_select`, `anonymous`, `closed`), optional `max_per_option`, creator/channel/message IDs, and timestamps.
- `cards_responses`: per-user votes, RSVPs, or checklist claims keyed by `(card_id, option_idx, user_id)` with `ON DELETE CASCADE`.
- **Migration 2** adds `cards_cards_guild_state`, `cards_cards_dm_state`, and `cards_cards_open` on `cards_cards`, and replaces `cards_responses_card` with `cards_responses_card_user` on `cards_responses (card_id, user_id)`.

## Control panel stats

Reports **Open cards** and **Total responses** on the status panel.

## Configuration

Standard feature gating lives under `[features.cards]` in `config.toml`:

```toml
[features.cards]
enabled = true
```

Supports `enabled`, `guilds`, `deny_guilds`, `channels`, and `deny_channels`.
