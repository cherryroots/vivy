//! Persistence for interactive Discord UI cards (`poll`, `rsvp`, `checklist`).
//!
//! Plain synchronous `rusqlite`; async handlers run these inside `ctx.db.call(...)`,
//! and unit tests run them on an in-memory SQLite database.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

/// Fixed options for every RSVP card (indices 0, 1, 2).
pub const RSVP_OPTIONS: [&str; 3] = ["Going", "Maybe", "Can't make it"];
/// Index of "Going" on an RSVP card (where `max_per_option` capacity applies).
pub const RSVP_GOING_IDX: usize = 0;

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
];

/// The three kinds of interactive cards supported by this feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardKind {
    Poll,
    Rsvp,
    Checklist,
}

impl CardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CardKind::Poll => "poll",
            CardKind::Rsvp => "rsvp",
            CardKind::Checklist => "checklist",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "poll" => Some(CardKind::Poll),
            "rsvp" => Some(CardKind::Rsvp),
            "checklist" => Some(CardKind::Checklist),
            _ => None,
        }
    }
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed(CardView),
    NotFound,
    AlreadyClosed,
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
    conn.execute(
        "INSERT INTO cards_cards (
            guild_id, channel_id, message_id, creator_id, kind, title, description,
            options_json, multi_select, anonymous, max_per_option, closed, created_at, closed_at
         ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11, NULL)",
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
#[cfg(test)]
pub fn get_card_view(conn: &Connection, card_id: i64) -> rusqlite::Result<Option<CardView>> {
    let Some(card) = get_card(conn, card_id)? else {
        return Ok(None);
    };
    let responses = load_responses(conn, card_id)?;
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
    let Some(card) = get_card(&tx, card_id)? else {
        return Ok(ToggleOutcome::NotFound);
    };
    if card.guild_id != expected_guild
        || card.channel_id != expected_channel
        || expected_message.is_some_and(|mid| card.message_id != Some(mid))
    {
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
    }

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
    if card.guild_id != expected_guild
        || card.channel_id != expected_channel
        || expected_message.is_some_and(|mid| card.message_id != Some(mid))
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

fn get_card(conn: &Connection, card_id: i64) -> rusqlite::Result<Option<Card>> {
    conn.query_row(
        "SELECT id, guild_id, channel_id, message_id, creator_id, kind, title, description,
                options_json, multi_select, anonymous, max_per_option, closed, created_at, closed_at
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
        closed: row.get::<_, i32>(12)? != 0,
        created_at: row.get(13)?,
        closed_at: row.get(14)?,
    })
}

fn load_responses(conn: &Connection, card_id: i64) -> rusqlite::Result<Vec<CardResponse>> {
    let mut stmt = conn.prepare(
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
}
