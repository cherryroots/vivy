# Interactive Cards (`cards`)

Vivy can post live, interactive **Discord Components V2** cards directly into a channel when asked in chat — polls with visual progress bars, event RSVPs with optional headcount caps, and claimable checklists — backed by SQLite so every card keeps working across restarts.

## Card types

### 1. Poll (`kind = "poll"`)
- 2 to 8 choices, displayed with Unicode progress bars (`████████░░ 67% (4)`) and voter names.
- **Single-choice** (default): clicking an option replaces your previous vote; clicking your current choice un-votes it.
- **Multi-select** (`multi_select = true`): each option toggles independently.
- **Anonymous** (`anonymous = true`): voter names are hidden on the card while vote counts and bars still update live.
- Option buttons wrap cleanly across ActionRows of up to 4 buttons each, with a `🔒 Close` button on the footer row.

### 2. Event RSVP (`kind = "rsvp"`)
- Fixed options: `✅ Going`, `❔ Maybe`, and `❌ Can't make it` (single-choice toggle; clicking your active choice clears your RSVP).
- Optional **capacity cap** (`capacity`): limits how many people can mark **Going**. When full, new **Going** clicks receive an ephemeral notice, while **Maybe**, **Can't make it**, and un-RSVPing remain available.
- Grouped attendee lists update live on the card.

### 3. Checklist (`kind = "checklist"`)
- 1 to 10 claimable items (`✅ **Snacks** — Cherry`, `⬜ **Drinks** — *unclaimed*).
- Clicking an unclaimed item claims it; clicking your own claimed item unclaims it.
- Items claimed by someone else are protected with an ephemeral message, except the card's creator or a bot admin (`admins` in `config.toml`) can click to release them.

### Closing cards
- Pressing **🔒 Close** on the card (or asking Vivy to close it via `close_interactive_card`) locks the card.
- Only the card's creator or a bot admin can close a card.
- Closed cards switch to a muted gray accent, disable all buttons, and display a `🔒 Closed` final tally banner.

## Chat tools

- `create_interactive_card` — posts a `poll`, `rsvp`, or `checklist` card directly into the current channel and returns its numeric card ID and link.
- `close_interactive_card` — closes an existing card by `card_id` (creator or bot admin only) and updates its live Discord message to the closed state.

## Persistence

Two SQLite tables (migration 1):

- `cards_cards`: card metadata, options JSON, flags (`multi_select`, `anonymous`, `closed`), optional `max_per_option`, creator/channel/message IDs, and timestamps.
- `cards_responses`: per-user votes, RSVPs, or checklist claims keyed by `(card_id, option_idx, user_id)` with an index on `(card_id)` and `ON DELETE CASCADE`.

## Control panel stats

Reports **Open cards** and **Total responses** on the status panel.

## Configuration

Standard feature gating lives under `[features.cards]` in `config.toml`:

```toml
[features.cards]
enabled = true
```

Supports `enabled`, `guilds`, `deny_guilds`, `channels`, and `deny_channels`.
