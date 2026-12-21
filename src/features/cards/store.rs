//! Persistence for interactive Discord UI cards (`poll`, `rsvp`, `checklist`, `counter`,
//! `reveal`, `teams`).
//!
//! Plain synchronous `rusqlite`; async handlers run these inside `ctx.db.call(...)`,
//! and unit tests run them on an in-memory SQLite database.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

/// Fixed options for every RSVP card (indices 0, 1, 2).
pub const RSVP_OPTIONS: [&str; 3] = ["Going", "Maybe", "Can't make it"];
/// Index of "Going" on an RSVP card (where `max_per_option` capacity applies).
pub const RSVP_GOING_IDX: usize = 0;
/// Maximum absolute value allowed for a counter entry.
pub const MAX_COUNTER_ABS: i64 = 999_999;

pub const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE cards_cards (
        id INTEGER PRIMARY KEY,
        guild_id INTEGER,
        channel_id INTEGER NOT NULL,
        message_id INTEGER,
        creator_id INTEGER NOT NULL,
        kind TEXT NOT NULL,
        title TEXT NOT NULL,
        description TEXT,
        options_json TEXT NOT NULL,
        multi_select INTEGER NOT NULL DEFAULT 0,
        anonymous INTEGER NOT NULL DEFAULT 0,
        max_per_option INTEGER,
        state_json TEXT NOT NULL DEFAULT '{}',
        closed INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        closed_at INTEGER
    );
    CREATE TABLE cards_responses (
        card_id INTEGER NOT NULL REFERENCES cards_cards (id) ON DELETE CASCADE,
        option_idx INTEGER NOT NULL,
        user_id INTEGER NOT NULL,
        user_name TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (card_id, option_idx, user_id)
    );
    CREATE INDEX cards_responses_card ON cards_responses (card_id);",
    // 2: covering indexes for dashboard/stats queries and card response user lookups
    "CREATE INDEX IF NOT EXISTS cards_cards_guild_state ON cards_cards (guild_id, closed, id DESC);
    CREATE INDEX IF NOT EXISTS cards_cards_dm_state ON cards_cards (channel_id, closed, id DESC) WHERE guild_id IS NULL;
    CREATE INDEX IF NOT EXISTS cards_cards_open ON cards_cards (closed);
    CREATE INDEX IF NOT EXISTS cards_responses_card_user ON cards_responses (card_id, user_id);
    DROP INDEX IF EXISTS cards_responses_card;",
];

/// The six kinds of interactive cards supported by this feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardKind {
    Poll,
    Rsvp,
    Checklist,
    Counter,
    Reveal,
    Teams,
}

impl CardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CardKind::Poll => "poll",
            CardKind::Rsvp => "rsvp",
            CardKind::Checklist => "checklist",
            CardKind::Counter => "counter",
            CardKind::Reveal => "reveal",
            CardKind::Teams => "teams",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "poll" => Some(CardKind::Poll),
            "rsvp" => Some(CardKind::Rsvp),
            "checklist" => Some(CardKind::Checklist),
            "counter" | "scoreboard" => Some(CardKind::Counter),
            "reveal" | "pages" | "paged" => Some(CardKind::Reveal),
            "teams" | "lobby" => Some(CardKind::Teams),
            _ => None,
        }
    }
}

/// Extra mutable JSON state for `counter` and `reveal` cards.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CardState {
    /// For `counter`: current signed integer value per counter index.
    pub counts: Vec<i64>,
    /// For `counter`: display name of whoever last modified a counter.
    pub last_actor: Option<String>,
    /// For `reveal` with 2+ pages: 0-based active page index.
    pub page: usize,
    /// For `reveal` with 1 hidden item: whether the spoiler/answer is currently revealed.
    pub revealed: bool,
}

impl CardState {
    pub fn initial(kind: CardKind, options_len: usize) -> Self {
        match kind {
            CardKind::Counter => Self {
                counts: vec![0; options_len],
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}

/// Navigation/toggle action on a `reveal` card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevealNav {
    Prev,
    Next,
    GoToPage(usize),
    ToggleReveal,
}

/// Compact summary row used by `/dashboard → Cards` and `list_interactive_cards`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardSummary {
    pub id: i64,
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub message_id: Option<u64>,
    pub creator_id: u64,
    pub kind: CardKind,
    pub title: String,
    pub closed: bool,
    pub created_at: i64,
    pub response_count: usize,
    pub unique_respondents: usize,
}

/// Parameters required to insert a new interactive card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCard {
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub creator_id: u64,
    pub kind: CardKind,
    pub title: String,
    pub description: Option<String>,
    pub options: Vec<String>,
    pub multi_select: bool,
    pub anonymous: bool,
    pub max_per_option: Option<u32>,
    pub created_at: i64,
}

/// A persisted interactive card row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub id: i64,
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub message_id: Option<u64>,
    pub creator_id: u64,
    pub kind: CardKind,
    pub title: String,
    pub description: Option<String>,
    pub options: Vec<String>,
    pub multi_select: bool,
    pub anonymous: bool,
    pub max_per_option: Option<u32>,
    pub state: CardState,
    pub closed: bool,
    pub created_at: i64,
    pub closed_at: Option<i64>,
}

/// One user's vote, RSVP selection, or checklist claim on a card option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardResponse {
    pub option_idx: usize,
    pub user_id: u64,
    pub user_name: String,
    pub updated_at: i64,
}

/// A card paired with all of its current responses, ordered deterministically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardView {
    pub card: Card,
    pub responses: Vec<CardResponse>,
}

/// Result of an atomic option button click.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToggleOutcome {
    Updated(CardView),
    NotFound,
    Closed,
    InvalidOption,
    OptionFull {
        option_label: String,
        limit: u32,
    },
    ClaimedByOther {
        item_label: String,
        claimant_name: String,
        claimant_id: u64,
    },
}

/// Result of attempting to close a card.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed(CardView),
    NotFound,
    AlreadyClosed,
    NotAuthorized { creator_id: u64 },
}

/// Result of attempting to reopen a closed card.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReopenOutcome {
    Reopened(CardView),
    NotFound,
    AlreadyOpen,
    NotAuthorized { creator_id: u64 },
}

/// Control-panel statistics for `cards`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub open_cards: usize,
    pub total_responses: usize,
}

/// Inserts a new card (initially without `message_id`) and returns its assigned `id`.
pub fn create_card(conn: &Connection, new: &NewCard) -> rusqlite::Result<i64> {
    let options_json = serde_json::to_string(&new.options).unwrap_or_else(|_| "[]".to_string());
    let state = CardState::initial(new.kind, new.options.len());
    let state_json = serde_json::to_string(&state).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO cards_cards (
            guild_id, channel_id, message_id, creator_id, kind, title, description,
            options_json, multi_select, anonymous, max_per_option, state_json,
            closed, created_at, closed_at
         ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12, NULL)",
        params![
            new.guild_id,
            new.channel_id,
            new.creator_id,
            new.kind.as_str(),
            new.title,
            new.description,
            options_json,
            i32::from(new.multi_select),
            i32::from(new.anonymous),
            new.max_per_option,
            state_json,
            new.created_at,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Saves the Discord `message_id` after the card has been posted.
pub fn set_message_id(conn: &Connection, card_id: i64, message_id: u64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE cards_cards SET message_id = ?2 WHERE id = ?1",
        params![card_id, message_id],
    )?;
    Ok(())
}

/// Deletes a card (used to roll back an unsent card if Discord rejects the initial send).
pub fn delete_card(conn: &Connection, card_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM cards_cards WHERE id = ?1", [card_id])?;
    Ok(())
}

/// Loads a card and all of its current responses.
pub fn get_card_view(conn: &Connection, card_id: i64) -> rusqlite::Result<Option<CardView>> {
    let Some(card) = get_card(conn, card_id)? else {
        return Ok(None);
    };
    let responses = load_responses(conn, card_id)?;
    Ok(Some(CardView { card, responses }))
}

/// Result of a read-only scoped card lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadCardScope {
    /// Card was not found, or belongs to a different guild/channel/message.
    NotFound,
    /// Card is in scope and already has a bound `message_id` (or no `expected_message` was passed).
    Found(Box<CardView>),
    /// Card is in scope, `expected_message` is `Some`, and `card.message_id` is still `None`,
    /// so a write transaction via [`get_card_view_in_scope`] is needed to bind `message_id`.
    NeedsBind,
}

/// Read-only scoped card view lookup suitable for [`crate::core::db::Db::read`].
pub fn read_card_view_in_scope(
    conn: &Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
) -> rusqlite::Result<ReadCardScope> {
    let Some(card) = get_card(conn, card_id)? else {
        return Ok(ReadCardScope::NotFound);
    };
    if card.guild_id != expected_guild || card.channel_id != expected_channel {
        return Ok(ReadCardScope::NotFound);
    }
    if let Some(mid) = expected_message {
        match card.message_id {
            Some(existing) if existing == mid => {}
            Some(_) => return Ok(ReadCardScope::NotFound),
            None => return Ok(ReadCardScope::NeedsBind),
        }
    }
    let responses = load_responses(conn, card_id)?;
    Ok(ReadCardScope::Found(Box::new(CardView { card, responses })))
}

/// Loads a card and its responses after verifying `(expected_guild, expected_channel)` and
/// optional `expected_message` match (returning `None` on mismatch to prevent cross-guild
/// enumeration).
pub fn get_card_view_in_scope(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
) -> rusqlite::Result<Option<CardView>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(None);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(None);
    }
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(Some(CardView { card, responses }))
}

/// Atomically applies a user's click on `option_idx` of `card_id`.
///
/// Rules by card kind:
/// - `poll` (`multi_select = false`): removes the user's previous vote on this card; clicking
///   their own current choice un-votes it.
/// - `poll` (`multi_select = true`): toggles `option_idx` independently for this user.
/// - `rsvp`: single-select toggle across `[Going, Maybe, Can't make it]`; enforces optional
///   `max_per_option` on `Going` (index 0) when adding a new Going response.
/// - `checklist`: claims an unclaimed item; unclaims if claimed by the same user; releases if
///   clicked by the card creator or a bot admin; otherwise returns `ClaimedByOther`.
#[allow(clippy::too_many_arguments)]
pub fn apply_option_click(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
    option_idx: usize,
    user_id: u64,
    user_name: &str,
    is_admin: bool,
    now: i64,
) -> rusqlite::Result<ToggleOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(ToggleOutcome::NotFound);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(ToggleOutcome::NotFound);
    }
    if card.closed {
        return Ok(ToggleOutcome::Closed);
    }
    if option_idx >= card.options.len() {
        return Ok(ToggleOutcome::InvalidOption);
    }

    let opt_i64 = option_idx as i64;
    match card.kind {
        CardKind::Poll if !card.multi_select => {
            let had_choice = has_response(&tx, card_id, opt_i64, user_id)?;
            tx.execute(
                "DELETE FROM cards_responses WHERE card_id = ?1 AND user_id = ?2",
                params![card_id, user_id],
            )?;
            if !had_choice {
                insert_response(&tx, card_id, opt_i64, user_id, user_name, now)?;
            }
        }
        CardKind::Poll => {
            let removed = tx.execute(
                "DELETE FROM cards_responses
                 WHERE card_id = ?1 AND option_idx = ?2 AND user_id = ?3",
                params![card_id, opt_i64, user_id],
            )?;
            if removed == 0 {
                insert_response(&tx, card_id, opt_i64, user_id, user_name, now)?;
            }
        }
        CardKind::Rsvp => {
            let had_choice = has_response(&tx, card_id, opt_i64, user_id)?;
            if had_choice {
                tx.execute(
                    "DELETE FROM cards_responses WHERE card_id = ?1 AND user_id = ?2",
                    params![card_id, user_id],
                )?;
            } else {
                if option_idx == RSVP_GOING_IDX
                    && let Some(limit) = card.max_per_option
                {
                    let count: u32 = tx.query_row(
                        "SELECT count(*) FROM cards_responses
                         WHERE card_id = ?1 AND option_idx = ?2",
                        params![card_id, opt_i64],
                        |row| row.get(0),
                    )?;
                    if count >= limit {
                        return Ok(ToggleOutcome::OptionFull {
                            option_label: card.options[option_idx].clone(),
                            limit,
                        });
                    }
                }
                tx.execute(
                    "DELETE FROM cards_responses WHERE card_id = ?1 AND user_id = ?2",
                    params![card_id, user_id],
                )?;
                insert_response(&tx, card_id, opt_i64, user_id, user_name, now)?;
            }
        }
        CardKind::Checklist => {
            let existing: Option<(u64, String)> = tx
                .query_row(
                    "SELECT user_id, user_name FROM cards_responses
                     WHERE card_id = ?1 AND option_idx = ?2
                     ORDER BY updated_at ASC LIMIT 1",
                    params![card_id, opt_i64],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            match existing {
                None => {
                    insert_response(&tx, card_id, opt_i64, user_id, user_name, now)?;
                }
                Some((claimant_id, _)) if claimant_id == user_id => {
                    tx.execute(
                        "DELETE FROM cards_responses
                         WHERE card_id = ?1 AND option_idx = ?2 AND user_id = ?3",
                        params![card_id, opt_i64, user_id],
                    )?;
                }
                Some(_) if user_id == card.creator_id || is_admin => {
                    tx.execute(
                        "DELETE FROM cards_responses WHERE card_id = ?1 AND option_idx = ?2",
                        params![card_id, opt_i64],
                    )?;
                }
                Some((claimant_id, claimant_name)) => {
                    return Ok(ToggleOutcome::ClaimedByOther {
                        item_label: card.options[option_idx].clone(),
                        claimant_name,
                        claimant_id,
                    });
                }
            }
        }
        CardKind::Teams => {
            let had_choice = has_response(&tx, card_id, opt_i64, user_id)?;
            if had_choice {
                tx.execute(
                    "DELETE FROM cards_responses
                     WHERE card_id = ?1 AND option_idx = ?2 AND user_id = ?3",
                    params![card_id, opt_i64, user_id],
                )?;
            } else {
                if let Some(limit) = card.max_per_option {
                    let count: u32 = tx.query_row(
                        "SELECT count(*) FROM cards_responses
                         WHERE card_id = ?1 AND option_idx = ?2",
                        params![card_id, opt_i64],
                        |row| row.get(0),
                    )?;
                    if count >= limit {
                        return Ok(ToggleOutcome::OptionFull {
                            option_label: card.options[option_idx].clone(),
                            limit,
                        });
                    }
                }
                if !card.multi_select {
                    tx.execute(
                        "DELETE FROM cards_responses WHERE card_id = ?1 AND user_id = ?2",
                        params![card_id, user_id],
                    )?;
                }
                insert_response(&tx, card_id, opt_i64, user_id, user_name, now)?;
            }
        }
        CardKind::Counter | CardKind::Reveal => {
            return Ok(ToggleOutcome::InvalidOption);
        }
    }

    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(ToggleOutcome::Updated(CardView { card, responses }))
}

/// Atomically increments or decrements `option_idx` on a `counter` card.
#[allow(clippy::too_many_arguments)]
pub fn apply_counter_step(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
    option_idx: usize,
    delta: i64,
    user_name: &str,
) -> rusqlite::Result<ToggleOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(ToggleOutcome::NotFound);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(ToggleOutcome::NotFound);
    }
    if card.closed {
        return Ok(ToggleOutcome::Closed);
    }
    if card.kind != CardKind::Counter || option_idx >= card.options.len() {
        return Ok(ToggleOutcome::InvalidOption);
    }
    if card.state.counts.len() < card.options.len() {
        card.state.counts.resize(card.options.len(), 0);
    }
    let next = card.state.counts[option_idx]
        .saturating_add(delta)
        .clamp(-MAX_COUNTER_ABS, MAX_COUNTER_ABS);
    card.state.counts[option_idx] = next;
    card.state.last_actor = Some(user_name.to_string());
    let state_json = serde_json::to_string(&card.state).unwrap_or_else(|_| "{}".to_string());
    tx.execute(
        "UPDATE cards_cards SET state_json = ?2 WHERE id = ?1",
        params![card_id, state_json],
    )?;
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(ToggleOutcome::Updated(CardView { card, responses }))
}

/// Resets all counts on a `counter` card back to zero (creator or bot admin only).
#[allow(clippy::too_many_arguments)]
pub fn reset_counter(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
    actor_id: u64,
    is_admin: bool,
    user_name: &str,
) -> rusqlite::Result<CloseOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(CloseOutcome::NotFound);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(CloseOutcome::NotFound);
    }
    if card.closed {
        return Ok(CloseOutcome::AlreadyClosed);
    }
    if card.kind != CardKind::Counter {
        return Ok(CloseOutcome::NotFound);
    }
    if actor_id != card.creator_id && !is_admin {
        return Ok(CloseOutcome::NotAuthorized {
            creator_id: card.creator_id,
        });
    }
    card.state.counts = vec![0; card.options.len()];
    card.state.last_actor = Some(format!("{user_name} (reset)"));
    let state_json = serde_json::to_string(&card.state).unwrap_or_else(|_| "{}".to_string());
    tx.execute(
        "UPDATE cards_cards SET state_json = ?2 WHERE id = ?1",
        params![card_id, state_json],
    )?;
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(CloseOutcome::Closed(CardView { card, responses }))
}

/// Atomically steps a paged `reveal` card or toggles a single-item spoiler `reveal` card.
pub fn apply_reveal_nav(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
    nav: RevealNav,
) -> rusqlite::Result<ToggleOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(ToggleOutcome::NotFound);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(ToggleOutcome::NotFound);
    }
    if card.closed {
        return Ok(ToggleOutcome::Closed);
    }
    if card.kind != CardKind::Reveal || card.options.is_empty() {
        return Ok(ToggleOutcome::InvalidOption);
    }

    match nav {
        RevealNav::ToggleReveal => {
            card.state.revealed = !card.state.revealed;
        }
        RevealNav::Prev => {
            let last = card.options.len().saturating_sub(1);
            card.state.page = if card.state.page == 0 {
                last
            } else {
                card.state.page - 1
            };
        }
        RevealNav::Next => {
            card.state.page = (card.state.page + 1) % card.options.len();
        }
        RevealNav::GoToPage(page) => {
            card.state.page = page.min(card.options.len().saturating_sub(1));
        }
    }

    let state_json = serde_json::to_string(&card.state).unwrap_or_else(|_| "{}".to_string());
    tx.execute(
        "UPDATE cards_cards SET state_json = ?2 WHERE id = ?1",
        params![card_id, state_json],
    )?;
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(ToggleOutcome::Updated(CardView { card, responses }))
}

/// Atomically closes `card_id` if it belongs to `(expected_guild, expected_channel)` (and
/// `expected_message` when provided) and `actor_id` is the creator or a bot admin.
/// Mismatched guild/channel/message returns `CloseOutcome::NotFound` to prevent cross-guild
/// enumeration and private title leaks.
#[allow(clippy::too_many_arguments)]
pub fn close_card(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
    actor_id: u64,
    is_admin: bool,
    now: i64,
) -> rusqlite::Result<CloseOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(CloseOutcome::NotFound);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(CloseOutcome::NotFound);
    }
    if card.closed {
        return Ok(CloseOutcome::AlreadyClosed);
    }
    if actor_id != card.creator_id && !is_admin {
        return Ok(CloseOutcome::NotAuthorized {
            creator_id: card.creator_id,
        });
    }
    tx.execute(
        "UPDATE cards_cards SET closed = 1, closed_at = ?2 WHERE id = ?1",
        params![card_id, now],
    )?;
    card.closed = true;
    card.closed_at = Some(now);
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(CloseOutcome::Closed(CardView { card, responses }))
}

/// Atomically reopens a closed card if it belongs to `(expected_guild, expected_channel)`
/// (and `expected_message` when provided) and `actor_id` is the creator or a bot admin.
#[allow(clippy::too_many_arguments)]
pub fn reopen_card(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
    actor_id: u64,
    is_admin: bool,
) -> rusqlite::Result<ReopenOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(ReopenOutcome::NotFound);
    };
    if !verify_and_bind_card(
        &tx,
        &mut card,
        expected_guild,
        expected_channel,
        expected_message,
    )? {
        return Ok(ReopenOutcome::NotFound);
    }
    if !card.closed {
        return Ok(ReopenOutcome::AlreadyOpen);
    }
    if actor_id != card.creator_id && !is_admin {
        return Ok(ReopenOutcome::NotAuthorized {
            creator_id: card.creator_id,
        });
    }
    tx.execute(
        "UPDATE cards_cards SET closed = 0, closed_at = NULL WHERE id = ?1",
        [card_id],
    )?;
    card.closed = false;
    card.closed_at = None;
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(ReopenOutcome::Reopened(CardView { card, responses }))
}

/// Atomically closes `card_id` within a guild (any channel) or a specific DM channel,
/// requiring `actor_id` to be the creator or a bot admin.
#[allow(clippy::too_many_arguments)]
pub fn close_card_in_scope(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: Option<u64>,
    actor_id: u64,
    is_admin: bool,
    now: i64,
) -> rusqlite::Result<CloseOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(CloseOutcome::NotFound);
    };
    if card.guild_id != expected_guild {
        return Ok(CloseOutcome::NotFound);
    }
    if expected_guild.is_none()
        && let Some(ch) = expected_channel
        && card.channel_id != ch
    {
        return Ok(CloseOutcome::NotFound);
    }
    if card.closed {
        return Ok(CloseOutcome::AlreadyClosed);
    }
    if actor_id != card.creator_id && !is_admin {
        return Ok(CloseOutcome::NotAuthorized {
            creator_id: card.creator_id,
        });
    }
    tx.execute(
        "UPDATE cards_cards SET closed = 1, closed_at = ?2 WHERE id = ?1",
        params![card_id, now],
    )?;
    card.closed = true;
    card.closed_at = Some(now);
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(CloseOutcome::Closed(CardView { card, responses }))
}

/// Atomically reopens `card_id` within a guild (any channel) or a specific DM channel,
/// requiring `actor_id` to be the creator or a bot admin.
pub fn reopen_card_in_scope(
    conn: &mut Connection,
    card_id: i64,
    expected_guild: Option<u64>,
    expected_channel: Option<u64>,
    actor_id: u64,
    is_admin: bool,
) -> rusqlite::Result<ReopenOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut card) = get_card(&tx, card_id)? else {
        return Ok(ReopenOutcome::NotFound);
    };
    if card.guild_id != expected_guild {
        return Ok(ReopenOutcome::NotFound);
    }
    if expected_guild.is_none()
        && let Some(ch) = expected_channel
        && card.channel_id != ch
    {
        return Ok(ReopenOutcome::NotFound);
    }
    if !card.closed {
        return Ok(ReopenOutcome::AlreadyOpen);
    }
    if actor_id != card.creator_id && !is_admin {
        return Ok(ReopenOutcome::NotAuthorized {
            creator_id: card.creator_id,
        });
    }
    tx.execute(
        "UPDATE cards_cards SET closed = 0, closed_at = NULL WHERE id = ?1",
        [card_id],
    )?;
    card.closed = false;
    card.closed_at = None;
    let responses = load_responses(&tx, card_id)?;
    tx.commit()?;
    Ok(ReopenOutcome::Reopened(CardView { card, responses }))
}

/// Lists cards in a guild (all channels) or in a single DM channel, open cards first then newest.
pub fn list_cards(
    conn: &Connection,
    guild_id: Option<u64>,
    channel_id: u64,
    include_closed: bool,
    limit: usize,
) -> rusqlite::Result<Vec<CardSummary>> {
    let limit = limit.clamp(1, 100) as i64;
    let closed_filter = if include_closed {
        ""
    } else {
        "AND c.closed = 0"
    };
    let (sql, scope_param) = match guild_id {
        Some(g) => (
            format!(
                "SELECT c.id, c.guild_id, c.channel_id, c.message_id, c.creator_id, c.kind,
                        c.title, c.closed, c.created_at,
                        (SELECT count(*) FROM cards_responses r WHERE r.card_id = c.id),
                        (SELECT count(DISTINCT r.user_id) FROM cards_responses r WHERE r.card_id = c.id)
                 FROM cards_cards c
                 WHERE c.guild_id = ?1 {closed_filter}
                 ORDER BY c.closed ASC, c.id DESC
                 LIMIT ?2"
            ),
            g,
        ),
        None => (
            format!(
                "SELECT c.id, c.guild_id, c.channel_id, c.message_id, c.creator_id, c.kind,
                        c.title, c.closed, c.created_at,
                        (SELECT count(*) FROM cards_responses r WHERE r.card_id = c.id),
                        (SELECT count(DISTINCT r.user_id) FROM cards_responses r WHERE r.card_id = c.id)
                 FROM cards_cards c
                 WHERE c.guild_id IS NULL AND c.channel_id = ?1 {closed_filter}
                 ORDER BY c.closed ASC, c.id DESC
                 LIMIT ?2"
            ),
            channel_id,
        ),
    };
    let mut stmt = conn.prepare_cached(&sql)?;
    stmt.query_map(params![scope_param, limit], |row| {
        let kind_raw: String = row.get(5)?;
        let kind = CardKind::parse(&kind_raw).unwrap_or(CardKind::Poll);
        Ok(CardSummary {
            id: row.get(0)?,
            guild_id: row.get(1)?,
            channel_id: row.get(2)?,
            message_id: row.get(3)?,
            creator_id: row.get(4)?,
            kind,
            title: row.get(6)?,
            closed: row.get::<_, i32>(7)? != 0,
            created_at: row.get(8)?,
            response_count: row.get(9)?,
            unique_respondents: row.get(10)?,
        })
    })?
    .collect()
}

/// Counts `(open_cards, total_cards)` in a guild or DM channel for `/dashboard`.
pub fn scope_counts(
    conn: &Connection,
    guild_id: Option<u64>,
    channel_id: u64,
) -> rusqlite::Result<(usize, usize)> {
    let (sql, scope_param) = match guild_id {
        Some(g) => (
            "SELECT count(*) FILTER (WHERE closed = 0), count(*) FROM cards_cards WHERE guild_id = ?1",
            g,
        ),
        None => (
            "SELECT count(*) FILTER (WHERE closed = 0), count(*) FROM cards_cards WHERE guild_id IS NULL AND channel_id = ?1",
            channel_id,
        ),
    };
    conn.query_row(sql, [scope_param], |row| Ok((row.get(0)?, row.get(1)?)))
}

/// Counts open cards and total responses for the control panel.
pub fn stats(conn: &Connection) -> rusqlite::Result<Stats> {
    let open_cards: usize = conn.query_row(
        "SELECT count(*) FROM cards_cards WHERE closed = 0",
        [],
        |row| row.get(0),
    )?;
    let total_responses: usize =
        conn.query_row("SELECT count(*) FROM cards_responses", [], |row| row.get(0))?;
    Ok(Stats {
        open_cards,
        total_responses,
    })
}

/// Verifies `(guild_id, channel_id, message_id)` match for `card`. If a user clicks a button
/// immediately after posting before `set_message_id` runs (`card.message_id.is_none()`), binds
/// `expected_message` inside the active transaction so the click succeeds cleanly.
fn verify_and_bind_card(
    tx: &Connection,
    card: &mut Card,
    expected_guild: Option<u64>,
    expected_channel: u64,
    expected_message: Option<u64>,
) -> rusqlite::Result<bool> {
    if card.guild_id != expected_guild || card.channel_id != expected_channel {
        return Ok(false);
    }
    if let Some(mid) = expected_message {
        match card.message_id {
            Some(existing) if existing == mid => {}
            Some(_) => return Ok(false),
            None => {
                tx.execute(
                    "UPDATE cards_cards SET message_id = ?2 WHERE id = ?1 AND message_id IS NULL",
                    params![card.id, mid],
                )?;
                card.message_id = Some(mid);
            }
        }
    }
    Ok(true)
}

fn get_card(conn: &Connection, card_id: i64) -> rusqlite::Result<Option<Card>> {
    conn.query_row(
        "SELECT id, guild_id, channel_id, message_id, creator_id, kind, title, description,
                options_json, multi_select, anonymous, max_per_option, state_json,
                closed, created_at, closed_at
         FROM cards_cards WHERE id = ?1",
        [card_id],
        card_from_row,
    )
    .optional()
}

fn card_from_row(row: &Row) -> rusqlite::Result<Card> {
    let kind_raw: String = row.get(5)?;
    let kind = CardKind::parse(&kind_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            format!("unknown card kind {kind_raw:?}").into(),
        )
    })?;
    let options_json: String = row.get(8)?;
    let options: Vec<String> = serde_json::from_str(&options_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let state_json: String = row.get(12)?;
    let state: CardState = serde_json::from_str(&state_json).unwrap_or_default();
    Ok(Card {
        id: row.get(0)?,
        guild_id: row.get(1)?,
        channel_id: row.get(2)?,
        message_id: row.get(3)?,
        creator_id: row.get(4)?,
        kind,
        title: row.get(6)?,
        description: row.get(7)?,
        options,
        multi_select: row.get::<_, i32>(9)? != 0,
        anonymous: row.get::<_, i32>(10)? != 0,
        max_per_option: row.get(11)?,
        state,
        closed: row.get::<_, i32>(13)? != 0,
        created_at: row.get(14)?,
        closed_at: row.get(15)?,
    })
}

fn load_responses(conn: &Connection, card_id: i64) -> rusqlite::Result<Vec<CardResponse>> {
    let mut stmt = conn.prepare_cached(
        "SELECT option_idx, user_id, user_name, updated_at
         FROM cards_responses
         WHERE card_id = ?1
         ORDER BY option_idx ASC, updated_at ASC, user_id ASC",
    )?;
    stmt.query_map([card_id], |row| {
        let idx: i64 = row.get(0)?;
        Ok(CardResponse {
            option_idx: idx.max(0) as usize,
            user_id: row.get(1)?,
            user_name: row.get(2)?,
            updated_at: row.get(3)?,
        })
    })?
    .collect()
}

fn has_response(
    conn: &Connection,
    card_id: i64,
    option_idx: i64,
    user_id: u64,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM cards_responses
            WHERE card_id = ?1 AND option_idx = ?2 AND user_id = ?3
         )",
        params![card_id, option_idx, user_id],
        |row| row.get::<_, i32>(0),
    )
    .map(|v| v != 0)
}

fn insert_response(
    conn: &Connection,
    card_id: i64,
    option_idx: i64,
    user_id: u64,
    user_name: &str,
    now: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO cards_responses (card_id, option_idx, user_id, user_name, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![card_id, option_idx, user_id, user_name, now],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::test_connection;

    fn conn() -> Connection {
        test_connection("cards", MIGRATIONS)
    }

    fn poll_card(multi_select: bool, anonymous: bool) -> NewCard {
        NewCard {
            guild_id: Some(100),
            channel_id: 200,
            creator_id: 1,
            kind: CardKind::Poll,
            title: "Dinner tonight?".into(),
            description: Some("Pick a spot".into()),
            options: vec!["Pizza".into(), "Ramen".into(), "Tacos".into()],
            multi_select,
            anonymous,
            max_per_option: None,
            created_at: 1_000,
        }
    }

    fn rsvp_card(capacity: Option<u32>) -> NewCard {
        NewCard {
            guild_id: Some(100),
            channel_id: 200,
            creator_id: 1,
            kind: CardKind::Rsvp,
            title: "Friday movie night".into(),
            description: Some("8pm in voice".into()),
            options: RSVP_OPTIONS.iter().map(|s| (*s).to_string()).collect(),
            multi_select: false,
            anonymous: false,
            max_per_option: capacity,
            created_at: 1_000,
        }
    }

    fn checklist_card() -> NewCard {
        NewCard {
            guild_id: Some(100),
            channel_id: 200,
            creator_id: 1,
            kind: CardKind::Checklist,
            title: "Potluck list".into(),
            description: None,
            options: vec!["Snacks".into(), "Drinks".into(), "Plates".into()],
            multi_select: false,
            anonymous: false,
            max_per_option: None,
            created_at: 1_000,
        }
    }

    #[test]
    fn single_select_poll_switches_and_unvotes() {
        let mut conn = conn();
        let id = create_card(&conn, &poll_card(false, false)).unwrap();
        set_message_id(&conn, id, 999).unwrap();

        // User 10 votes for Pizza (0).
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            Some(999),
            0,
            10,
            "Alice",
            false,
            1_010,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(view.card.message_id, Some(999));
        assert_eq!(view.responses.len(), 1);
        assert_eq!(view.responses[0].option_idx, 0);

        // User 10 clicks Ramen (1) -> replaces previous vote.
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            Some(999),
            1,
            10,
            "Alice",
            false,
            1_020,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(view.responses.len(), 1);
        assert_eq!(view.responses[0].option_idx, 1);

        // User 20 votes for Pizza (0) -> both users present.
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            Some(999),
            0,
            20,
            "Bob",
            false,
            1_025,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(view.responses.len(), 2);

        // User 10 clicks Ramen (1) again -> un-votes, leaving only Bob.
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            Some(999),
            1,
            10,
            "Alice",
            false,
            1_030,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(view.responses.len(), 1);
        assert_eq!(view.responses[0].user_id, 20);
        assert_eq!(view.responses[0].option_idx, 0);
    }

    #[test]
    fn multi_select_poll_toggles_each_option_independently() {
        let mut conn = conn();
        let id = create_card(&conn, &poll_card(true, false)).unwrap();

        // User 10 selects Pizza (0) and Tacos (2).
        apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            10,
            "Alice",
            false,
            1_010,
        )
        .unwrap();
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            2,
            10,
            "Alice",
            false,
            1_020,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        let picks: Vec<usize> = view.responses.iter().map(|r| r.option_idx).collect();
        assert_eq!(picks, vec![0, 2]);

        // Clicking Pizza (0) removes only Pizza; Tacos (2) stays.
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            10,
            "Alice",
            false,
            1_030,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        let picks: Vec<usize> = view.responses.iter().map(|r| r.option_idx).collect();
        assert_eq!(picks, vec![2]);
    }

    #[test]
    fn rsvp_enforces_going_capacity_and_allows_unrsvp_and_other_choices() {
        let mut conn = conn();
        let id = create_card(&conn, &rsvp_card(Some(2))).unwrap();

        // Two users fill Going (0).
        assert!(matches!(
            apply_option_click(
                &mut conn,
                id,
                Some(100),
                200,
                None,
                0,
                10,
                "Alice",
                false,
                1_010
            )
            .unwrap(),
            ToggleOutcome::Updated(_)
        ));
        assert!(matches!(
            apply_option_click(
                &mut conn,
                id,
                Some(100),
                200,
                None,
                0,
                20,
                "Bob",
                false,
                1_020
            )
            .unwrap(),
            ToggleOutcome::Updated(_)
        ));

        // Third user cannot click Going when full.
        assert_eq!(
            apply_option_click(
                &mut conn,
                id,
                Some(100),
                200,
                None,
                0,
                30,
                "Cara",
                false,
                1_030
            )
            .unwrap(),
            ToggleOutcome::OptionFull {
                option_label: "Going".into(),
                limit: 2,
            }
        );

        // Third user CAN still choose Maybe (1) or Can't make it (2).
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            1,
            30,
            "Cara",
            false,
            1_040,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(view.responses.len(), 3);

        // Alice clicks Going (0) again to un-RSVP, freeing one spot.
        assert!(matches!(
            apply_option_click(
                &mut conn,
                id,
                Some(100),
                200,
                None,
                0,
                10,
                "Alice",
                false,
                1_050
            )
            .unwrap(),
            ToggleOutcome::Updated(_)
        ));

        // Now Cara can switch from Maybe (1) to Going (0).
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            30,
            "Cara",
            false,
            1_060,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        let going: Vec<u64> = view
            .responses
            .iter()
            .filter(|r| r.option_idx == 0)
            .map(|r| r.user_id)
            .collect();
        assert_eq!(going, vec![20, 30]);
    }

    #[test]
    fn checklist_claim_unclaim_and_release_permissions() {
        let mut conn = conn();
        let id = create_card(&conn, &checklist_card()).unwrap();

        // User 10 claims Snacks (0).
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            10,
            "Alice",
            false,
            1_010,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert_eq!(view.responses.len(), 1);
        assert_eq!(view.responses[0].user_id, 10);

        // Another regular user (20) cannot steal or unclaim Snacks (0).
        assert_eq!(
            apply_option_click(
                &mut conn,
                id,
                Some(100),
                200,
                None,
                0,
                20,
                "Bob",
                false,
                1_020
            )
            .unwrap(),
            ToggleOutcome::ClaimedByOther {
                item_label: "Snacks".into(),
                claimant_name: "Alice".into(),
                claimant_id: 10,
            }
        );

        // User 10 can unclaim their own item.
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            10,
            "Alice",
            false,
            1_030,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert!(view.responses.is_empty());

        // User 20 claims Snacks (0); creator (1) can release it.
        apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            20,
            "Bob",
            false,
            1_040,
        )
        .unwrap();
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            0,
            1,
            "Creator",
            false,
            1_050,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert!(view.responses.is_empty());

        // User 20 claims Drinks (1); bot admin (99) can release it.
        apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            1,
            20,
            "Bob",
            false,
            1_060,
        )
        .unwrap();
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            None,
            1,
            99,
            "Admin",
            true,
            1_070,
        )
        .unwrap() else {
            panic!("expected Updated");
        };
        assert!(view.responses.is_empty());
    }

    #[test]
    fn close_authorization_and_closed_card_rejects_clicks() {
        let mut conn = conn();
        let poll_id = create_card(&conn, &poll_card(false, false)).unwrap();
        set_message_id(&conn, poll_id, 555).unwrap();
        let rsvp_id = create_card(&conn, &rsvp_card(None)).unwrap();

        apply_option_click(
            &mut conn,
            poll_id,
            Some(100),
            200,
            Some(555),
            0,
            10,
            "Alice",
            false,
            1_010,
        )
        .unwrap();

        // Cross-guild, cross-channel, and wrong-message requests return NotFound
        // (even for creator or bot admin) to prevent enumeration and title leaks.
        assert_eq!(
            close_card(&mut conn, poll_id, Some(999), 200, None, 1, true, 1_045).unwrap(),
            CloseOutcome::NotFound
        );
        assert_eq!(
            close_card(&mut conn, poll_id, None, 200, None, 1, true, 1_045).unwrap(),
            CloseOutcome::NotFound
        );
        assert_eq!(
            close_card(&mut conn, poll_id, Some(100), 201, None, 1, true, 1_045).unwrap(),
            CloseOutcome::NotFound
        );
        assert_eq!(
            close_card(
                &mut conn,
                poll_id,
                Some(100),
                200,
                Some(777),
                1,
                true,
                1_045
            )
            .unwrap(),
            CloseOutcome::NotFound
        );
        assert_eq!(
            apply_option_click(
                &mut conn,
                poll_id,
                Some(999),
                200,
                Some(555),
                1,
                20,
                "Bob",
                false,
                1_046
            )
            .unwrap(),
            ToggleOutcome::NotFound
        );
        assert_eq!(
            apply_option_click(
                &mut conn,
                poll_id,
                Some(100),
                201,
                Some(555),
                1,
                20,
                "Bob",
                false,
                1_046
            )
            .unwrap(),
            ToggleOutcome::NotFound
        );
        assert_eq!(
            apply_option_click(
                &mut conn,
                poll_id,
                Some(100),
                200,
                Some(777),
                1,
                20,
                "Bob",
                false,
                1_046
            )
            .unwrap(),
            ToggleOutcome::NotFound
        );
        // None of those rejected clicks mutated the card.
        assert_eq!(
            get_card_view(&conn, poll_id)
                .unwrap()
                .unwrap()
                .responses
                .len(),
            1
        );

        // Non-creator non-admin cannot close.
        assert_eq!(
            close_card(
                &mut conn,
                poll_id,
                Some(100),
                200,
                Some(555),
                10,
                false,
                1_050
            )
            .unwrap(),
            CloseOutcome::NotAuthorized { creator_id: 1 }
        );

        // Creator can close in the card's own guild/channel/message.
        let CloseOutcome::Closed(view) = close_card(
            &mut conn,
            poll_id,
            Some(100),
            200,
            Some(555),
            1,
            false,
            1_060,
        )
        .unwrap() else {
            panic!("expected Closed");
        };
        assert!(view.card.closed);
        assert_eq!(view.card.closed_at, Some(1_060));
        assert_eq!(view.responses.len(), 1);

        // Closing again returns AlreadyClosed in the right channel, but still NotFound elsewhere.
        assert_eq!(
            close_card(&mut conn, poll_id, Some(100), 200, None, 1, false, 1_070).unwrap(),
            CloseOutcome::AlreadyClosed
        );
        assert_eq!(
            close_card(&mut conn, poll_id, Some(999), 200, None, 1, true, 1_070).unwrap(),
            CloseOutcome::NotFound
        );

        // Clicking an option on a closed card returns Closed.
        assert_eq!(
            apply_option_click(
                &mut conn,
                poll_id,
                Some(100),
                200,
                Some(555),
                1,
                20,
                "Bob",
                false,
                1_080
            )
            .unwrap(),
            ToggleOutcome::Closed
        );

        // Bot admin can close someone else's card in the same guild/channel.
        assert!(matches!(
            close_card(&mut conn, rsvp_id, Some(100), 200, None, 99, true, 1_090).unwrap(),
            CloseOutcome::Closed(_)
        ));
    }

    #[test]
    fn stats_invalid_ids_and_delete_cascade() {
        let mut conn = conn();
        assert_eq!(
            apply_option_click(
                &mut conn,
                404,
                Some(100),
                200,
                None,
                0,
                10,
                "Alice",
                false,
                1_000
            )
            .unwrap(),
            ToggleOutcome::NotFound
        );
        assert_eq!(
            close_card(&mut conn, 404, Some(100), 200, None, 1, true, 1_000).unwrap(),
            CloseOutcome::NotFound
        );

        let id1 = create_card(&conn, &poll_card(true, false)).unwrap();
        let id2 = create_card(&conn, &checklist_card()).unwrap();
        assert_eq!(
            apply_option_click(
                &mut conn,
                id1,
                Some(100),
                200,
                None,
                99,
                10,
                "Alice",
                false,
                1_000
            )
            .unwrap(),
            ToggleOutcome::InvalidOption
        );

        apply_option_click(
            &mut conn,
            id1,
            Some(100),
            200,
            None,
            0,
            10,
            "Alice",
            false,
            1_010,
        )
        .unwrap();
        apply_option_click(
            &mut conn,
            id1,
            Some(100),
            200,
            None,
            1,
            10,
            "Alice",
            false,
            1_011,
        )
        .unwrap();
        apply_option_click(
            &mut conn,
            id2,
            Some(100),
            200,
            None,
            0,
            20,
            "Bob",
            false,
            1_012,
        )
        .unwrap();
        assert_eq!(
            stats(&conn).unwrap(),
            Stats {
                open_cards: 2,
                total_responses: 3,
            }
        );

        close_card(&mut conn, id1, Some(100), 200, None, 1, false, 1_020).unwrap();
        assert_eq!(
            stats(&conn).unwrap(),
            Stats {
                open_cards: 1,
                total_responses: 3,
            }
        );

        delete_card(&conn, id1).unwrap();
        assert!(get_card_view(&conn, id1).unwrap().is_none());
        assert_eq!(
            stats(&conn).unwrap(),
            Stats {
                open_cards: 1,
                total_responses: 1,
            }
        );
    }

    #[test]
    fn counter_reveal_and_teams_state_transitions() {
        let mut conn = conn();

        // Counter: increment, decrement, unauthorized reset rejected, creator reset succeeds.
        let cid = create_card(
            &conn,
            &NewCard {
                guild_id: Some(100),
                channel_id: 200,
                creator_id: 1,
                kind: CardKind::Counter,
                title: "Score".into(),
                description: None,
                options: vec!["Red".into(), "Blue".into()],
                multi_select: false,
                anonymous: false,
                max_per_option: None,
                created_at: 1_000,
            },
        )
        .unwrap();
        set_message_id(&conn, cid, 500).unwrap();

        let ToggleOutcome::Updated(v) =
            apply_counter_step(&mut conn, cid, Some(100), 200, Some(500), 0, 1, "Alice").unwrap()
        else {
            panic!("expected updated counter");
        };
        assert_eq!(v.card.state.counts, vec![1, 0]);
        assert_eq!(v.card.state.last_actor.as_deref(), Some("Alice"));

        let ToggleOutcome::Updated(v) =
            apply_counter_step(&mut conn, cid, Some(100), 200, Some(500), 1, -1, "Bob").unwrap()
        else {
            panic!("expected decremented counter");
        };
        assert_eq!(v.card.state.counts, vec![1, -1]);

        assert_eq!(
            reset_counter(&mut conn, cid, Some(100), 200, Some(500), 2, false, "Bob").unwrap(),
            CloseOutcome::NotAuthorized { creator_id: 1 }
        );
        let CloseOutcome::Closed(v) = reset_counter(
            &mut conn,
            cid,
            Some(100),
            200,
            Some(500),
            1,
            false,
            "Creator",
        )
        .unwrap() else {
            panic!("expected reset counter");
        };
        assert_eq!(v.card.state.counts, vec![0, 0]);

        // Reveal: single-item toggles revealed; multi-page wraps Prev/Next cleanly.
        let rid = create_card(
            &conn,
            &NewCard {
                guild_id: Some(100),
                channel_id: 200,
                creator_id: 1,
                kind: CardKind::Reveal,
                title: "Guide".into(),
                description: None,
                options: vec!["P1".into(), "P2".into(), "P3".into()],
                multi_select: false,
                anonymous: false,
                max_per_option: None,
                created_at: 1_000,
            },
        )
        .unwrap();
        let ToggleOutcome::Updated(v) =
            apply_reveal_nav(&mut conn, rid, Some(100), 200, None, RevealNav::Prev).unwrap()
        else {
            panic!("expected prev wrap");
        };
        assert_eq!(v.card.state.page, 2);
        let ToggleOutcome::Updated(v) =
            apply_reveal_nav(&mut conn, rid, Some(100), 200, None, RevealNav::Next).unwrap()
        else {
            panic!("expected next wrap");
        };
        assert_eq!(v.card.state.page, 0);

        // Teams: single-team switch, per-team cap enforcement, and un-join toggle.
        let tid = create_card(
            &conn,
            &NewCard {
                guild_id: Some(100),
                channel_id: 200,
                creator_id: 1,
                kind: CardKind::Teams,
                title: "Squads".into(),
                description: None,
                options: vec!["Alpha".into(), "Bravo".into()],
                multi_select: false,
                anonymous: false,
                max_per_option: Some(1),
                created_at: 1_000,
            },
        )
        .unwrap();
        let ToggleOutcome::Updated(v) =
            apply_option_click(&mut conn, tid, Some(100), 200, None, 0, 10, "A", false, 1).unwrap()
        else {
            panic!("expected join Alpha");
        };
        assert_eq!(v.responses.len(), 1);
        // Second user blocked from Alpha (cap=1)
        assert_eq!(
            apply_option_click(&mut conn, tid, Some(100), 200, None, 0, 11, "B", false, 2).unwrap(),
            ToggleOutcome::OptionFull {
                option_label: "Alpha".into(),
                limit: 1,
            }
        );
        // First user switches to Bravo, freeing Alpha
        let ToggleOutcome::Updated(v) =
            apply_option_click(&mut conn, tid, Some(100), 200, None, 1, 10, "A", false, 3).unwrap()
        else {
            panic!("expected switch to Bravo");
        };
        assert_eq!(v.responses.len(), 1);
        assert_eq!(v.responses[0].option_idx, 1);
        // Second user can now join Alpha
        let ToggleOutcome::Updated(v) =
            apply_option_click(&mut conn, tid, Some(100), 200, None, 0, 11, "B", false, 4).unwrap()
        else {
            panic!("expected B to join Alpha");
        };
        assert_eq!(v.responses.len(), 2);
    }

    #[test]
    fn immediate_click_before_set_message_id_binds_message_id() {
        let mut conn = conn();
        let id = create_card(&conn, &poll_card(false, false)).unwrap();

        // message_id is still NULL right after send(), before set_message_id() runs.
        let ToggleOutcome::Updated(view) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            Some(777),
            0,
            10,
            "Alice",
            false,
            1_001,
        )
        .unwrap() else {
            panic!("expected immediate click to succeed and bind message_id");
        };
        assert_eq!(view.card.message_id, Some(777));
        assert_eq!(
            get_card_view(&conn, id).unwrap().unwrap().card.message_id,
            Some(777)
        );

        // Once bound, a different message_id is rejected as NotFound.
        assert_eq!(
            apply_option_click(
                &mut conn,
                id,
                Some(100),
                200,
                Some(888),
                1,
                11,
                "Bob",
                false,
                1_002,
            )
            .unwrap(),
            ToggleOutcome::NotFound
        );
    }

    #[test]
    fn reopen_card_enforces_scope_auth_and_re_enables_voting() {
        let mut conn = conn();
        let id = create_card(&conn, &poll_card(false, false)).unwrap();
        set_message_id(&conn, id, 555).unwrap();

        // Already open
        assert_eq!(
            reopen_card(&mut conn, id, Some(100), 200, Some(555), 1, false).unwrap(),
            ReopenOutcome::AlreadyOpen
        );

        // Close as creator
        let CloseOutcome::Closed(_) =
            close_card(&mut conn, id, Some(100), 200, Some(555), 1, false, 1_100).unwrap()
        else {
            panic!("expected Closed");
        };

        // Random user cannot reopen
        assert_eq!(
            reopen_card(&mut conn, id, Some(100), 200, Some(555), 99, false).unwrap(),
            ReopenOutcome::NotAuthorized { creator_id: 1 }
        );

        // Wrong guild returns NotFound
        assert_eq!(
            reopen_card(&mut conn, id, Some(999), 200, Some(555), 1, true).unwrap(),
            ReopenOutcome::NotFound
        );

        // Admin can reopen
        let ReopenOutcome::Reopened(view) =
            reopen_card(&mut conn, id, Some(100), 200, Some(555), 99, true).unwrap()
        else {
            panic!("expected Reopened");
        };
        assert!(!view.card.closed);
        assert_eq!(view.card.closed_at, None);

        // Voting works again
        let ToggleOutcome::Updated(after) = apply_option_click(
            &mut conn,
            id,
            Some(100),
            200,
            Some(555),
            0,
            10,
            "Alice",
            false,
            1_200,
        )
        .unwrap() else {
            panic!("expected Updated after reopen");
        };
        assert_eq!(after.responses.len(), 1);
    }

    #[test]
    fn read_card_view_in_scope_detects_needs_bind_and_reads_bound_cards() {
        let mut conn = conn();
        let id = create_card(&conn, &poll_card(false, false)).unwrap();

        // While message_id is NULL and expected_message is Some, returns NeedsBind without writing.
        assert_eq!(
            read_card_view_in_scope(&conn, id, Some(100), 200, Some(777)).unwrap(),
            ReadCardScope::NeedsBind
        );
        // Wrong scope still returns NotFound.
        assert_eq!(
            read_card_view_in_scope(&conn, id, Some(999), 200, Some(777)).unwrap(),
            ReadCardScope::NotFound
        );

        // Once bound via get_card_view_in_scope, read_card_view_in_scope returns Found.
        let bound = get_card_view_in_scope(&mut conn, id, Some(100), 200, Some(777))
            .unwrap()
            .expect("should bind");
        assert_eq!(
            read_card_view_in_scope(&conn, id, Some(100), 200, Some(777)).unwrap(),
            ReadCardScope::Found(Box::new(bound))
        );
        assert_eq!(
            read_card_view_in_scope(&conn, id, Some(100), 200, Some(888)).unwrap(),
            ReadCardScope::NotFound
        );
    }
}
