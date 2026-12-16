//! Chat tools for creating and closing interactive Components V2 cards.

use chrono::Utc;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::store::{
    self, Card, CardKind, CardState, CardView, CloseOutcome, NewCard, RSVP_OPTIONS, ReopenOutcome,
};
use super::ui;
use crate::ai::ToolDef;
use crate::core::{Asker, BotCtx, Result, user_error};
use crate::util::discord::{ChannelId, GuildId, MessageId, message_link};

pub const CREATE_TOOL: &str = "create_interactive_card";
pub const CLOSE_TOOL: &str = "close_interactive_card";
pub const REOPEN_TOOL: &str = "reopen_interactive_card";
pub const LIST_TOOL: &str = "list_interactive_cards";

const MAX_TITLE_CHARS: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 1000;
const MAX_OPTION_CHARS: usize = 100;
const MAX_REVEAL_PAGE_CHARS: usize = 1800;
const MIN_POLL_OPTIONS: usize = 2;
const MAX_POLL_OPTIONS: usize = 8;
const MIN_CHECKLIST_ITEMS: usize = 1;
const MAX_CHECKLIST_ITEMS: usize = 10;
const MIN_COUNTER_ITEMS: usize = 1;
const MAX_COUNTER_ITEMS: usize = 6;
const MIN_REVEAL_PAGES: usize = 1;
const MAX_REVEAL_PAGES: usize = 12;
const MIN_TEAMS_OPTIONS: usize = 2;
const MAX_TEAMS_OPTIONS: usize = 8;
const MAX_CAPACITY: u32 = 1000;

pub fn defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: CREATE_TOOL,
            description: "Create a live interactive poll, RSVP, checklist, counter/scoreboard, spoiler/paged reveal, or team signup card directly in this channel (`poll`, `rsvp`, `checklist`, `counter`, `reveal`, `teams`). \
Prefer `create_poll` for quick timed native polls; use `kind: \"poll\"` here for anonymous voting, manual close/reopen, or a live visual card. \
Posts immediately—keep your reply short and don't repeat the card's contents.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["poll", "rsvp", "checklist", "counter", "reveal", "teams"],
                        "description": "`poll` (progress bars), `rsvp` (Going/Maybe/Can't), `checklist` (claimable items), `counter` (+/- tally + Reset), `reveal` (1 spoiler toggle or 2–12 pages), `teams` (joinable roles)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Title/question (<=200 chars)."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional details/instructions (<=1000 chars)."
                    },
                    "options": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Items: 2–8 for poll/teams, 1–10 for checklist, 1–6 for counter, 1 spoiler or 2–12 pages (<=1800 chars each) for reveal; ignored for rsvp."
                    },
                    "multi_select": {
                        "type": "boolean",
                        "description": "Allow multiple choices (`poll`/`teams`, default false)."
                    },
                    "anonymous": {
                        "type": "boolean",
                        "description": "Hide voter names (`poll`, default false)."
                    },
                    "capacity": {
                        "type": "integer",
                        "description": "Positive cap for `rsvp` (Going) or `teams` (per team)."
                    }
                },
                "required": ["kind", "title"],
            }),
        },
        ToolDef {
            name: CLOSE_TOOL,
            description: "Closes an interactive card by its card_id (works across channels in the same server), locking its buttons and showing the final tally. Only the card's creator or a bot admin can close it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "card_id": {
                        "type": "integer",
                        "description": "The numeric card ID returned when the card was created (or shown on the card footer)."
                    }
                },
                "required": ["card_id"],
            }),
        },
        ToolDef {
            name: REOPEN_TOOL,
            description: "Reopens a previously closed interactive card by its card_id (works across channels in the same server), re-enabling its buttons. Only the card's creator or a bot admin can reopen it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "card_id": {
                        "type": "integer",
                        "description": "The numeric card ID to reopen."
                    }
                },
                "required": ["card_id"],
            }),
        },
        ToolDef {
            name: LIST_TOOL,
            description: "Lists open (or recent) interactive cards (polls, RSVPs, checklists, counters, reveals, teams) in this server or DM with their card IDs, response counts, and jump links.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "include_closed": {
                        "type": "boolean",
                        "description": "Include closed cards too (default false)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum cards to return (1–25, default 15)."
                    }
                }
            }),
        },
    ]
}

pub async fn run(ctx: &BotCtx, asker: &Asker, name: &str, args: &Value) -> Result<String> {
    match name {
        CREATE_TOOL => run_create(ctx, asker, args).await,
        CLOSE_TOOL => run_close(ctx, asker, args).await,
        REOPEN_TOOL => run_reopen(ctx, asker, args).await,
        LIST_TOOL => run_list(ctx, asker, args).await,
        _ => Err(user_error(format!("cards has no tool named {name}"))),
    }
}

async fn run_create(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let now = Utc::now().timestamp();
    let new_card = parse_create_args(
        args,
        asker.guild.map(|g| g.get()),
        asker.channel.get(),
        asker.user.get(),
        now,
    )
    .map_err(user_error)?;

    let to_insert = new_card.clone();
    let card_id = ctx
        .db
        .call(move |conn| Ok(store::create_card(conn, &to_insert)?))
        .await?;

    let initial_view = CardView {
        card: Card {
            id: card_id,
            guild_id: new_card.guild_id,
            channel_id: new_card.channel_id,
            message_id: None,
            creator_id: new_card.creator_id,
            kind: new_card.kind,
            title: new_card.title.clone(),
            description: new_card.description.clone(),
            options: new_card.options.clone(),
            multi_select: new_card.multi_select,
            anonymous: new_card.anonymous,
            max_per_option: new_card.max_per_option,
            state: CardState::initial(new_card.kind, new_card.options.len()),
            closed: false,
            created_at: new_card.created_at,
            closed_at: None,
        },
        responses: Vec::new(),
    };

    let draft = ui::render_card(&initial_view);
    let posted = match draft.send(&ctx.http, asker.channel).await {
        Ok(msg) => msg,
        Err(err) => {
            // Avoid leaving an orphaned card row when Discord refuses the send.
            if let Err(cleanup_err) = ctx
                .db
                .call(move |conn| Ok(store::delete_card(conn, card_id)?))
                .await
            {
                warn!(card_id, "failed to clean up unsent card: {cleanup_err:#}");
            }
            return Err(user_error(format!(
                "Couldn't post the interactive card in this channel: {err:#}"
            )));
        }
    };

    let message_id = posted.id.get();
    ctx.db
        .call(move |conn| Ok(store::set_message_id(conn, card_id, message_id)?))
        .await?;

    info!(
        card_id,
        kind = new_card.kind.as_str(),
        channel = %asker.channel,
        message_id,
        "posted interactive card"
    );

    let link = message_link(asker.guild, asker.channel, posted.id);
    let mut ignored = Vec::new();
    if new_card.kind == CardKind::Rsvp
        && args
            .get("options")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        ignored.push("`options` (RSVP always uses Going / Maybe / Can't make it)");
    }
    if !matches!(new_card.kind, CardKind::Poll | CardKind::Teams)
        && args.get("multi_select").and_then(Value::as_bool) == Some(true)
    {
        ignored.push("`multi_select` (only applies to poll/teams)");
    }
    if new_card.kind != CardKind::Poll
        && args.get("anonymous").and_then(Value::as_bool) == Some(true)
    {
        ignored.push("`anonymous` (only applies to poll)");
    }
    if !matches!(new_card.kind, CardKind::Rsvp | CardKind::Teams)
        && args.get("capacity").is_some_and(|v| !v.is_null())
    {
        ignored.push("`capacity` (only applies to rsvp/teams)");
    }
    let ignored_note = if ignored.is_empty() {
        String::new()
    } else {
        format!(
            " Note: ignored inapplicable parameters: {}.",
            ignored.join(", ")
        )
    };
    Ok(format!(
        "Posted {} card #{card_id} ({link}). The interactive card is already visible in the channel — keep your reply short and don't repeat the card's title or options.{ignored_note}",
        new_card.kind.as_str()
    ))
}

async fn run_close(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let card_id = parse_card_id(args).map_err(user_error)?;
    let expected_guild = asker.guild.map(|g| g.get());
    let expected_channel = if expected_guild.is_some() {
        None
    } else {
        Some(asker.channel.get())
    };
    let actor_id = asker.user.get();
    let is_admin = ctx.can_admin(asker.user);
    let now = Utc::now().timestamp();

    let lock = super::card_lock(card_id);
    let _card_guard = lock.lock().await;

    let outcome = ctx
        .db
        .call(move |conn| {
            Ok(store::close_card_in_scope(
                conn,
                card_id,
                expected_guild,
                expected_channel,
                actor_id,
                is_admin,
                now,
            )?)
        })
        .await?;

    match outcome {
        CloseOutcome::NotFound => Err(user_error(format!(
            "No interactive card with ID #{card_id} in this {}.",
            if expected_guild.is_some() {
                "server"
            } else {
                "DM"
            }
        ))),
        CloseOutcome::AlreadyClosed => {
            Err(user_error(format!("Card #{card_id} is already closed.")))
        }
        CloseOutcome::NotAuthorized { .. } => Err(user_error(
            "Only the card's creator or a bot admin can close this card.",
        )),
        CloseOutcome::Closed(view) => {
            let mut note = String::new();
            if let Some(msg_id) = view.card.message_id {
                let draft = ui::render_card(&view);
                if let Err(err) = draft
                    .edit(
                        &ctx.http,
                        ChannelId::new(view.card.channel_id),
                        MessageId::new(msg_id),
                    )
                    .await
                {
                    warn!(
                        card_id,
                        message_id = msg_id,
                        "couldn't edit closed card message: {err:#}"
                    );
                    note = " (The original Discord message could not be edited.)".to_string();
                }
            }
            info!(
                card_id,
                actor = actor_id,
                "closed interactive card via tool"
            );
            Ok(format!(
                "Closed card #{card_id} (\"{}\").{note}",
                view.card.title
            ))
        }
    }
}

async fn run_reopen(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let card_id = parse_card_id(args).map_err(user_error)?;
    let expected_guild = asker.guild.map(|g| g.get());
    let expected_channel = if expected_guild.is_some() {
        None
    } else {
        Some(asker.channel.get())
    };
    let actor_id = asker.user.get();
    let is_admin = ctx.can_admin(asker.user);

    let lock = super::card_lock(card_id);
    let _card_guard = lock.lock().await;

    let outcome = ctx
        .db
        .call(move |conn| {
            Ok(store::reopen_card_in_scope(
                conn,
                card_id,
                expected_guild,
                expected_channel,
                actor_id,
                is_admin,
            )?)
        })
        .await?;

    match outcome {
        ReopenOutcome::NotFound => Err(user_error(format!(
            "No interactive card with ID #{card_id} in this {}.",
            if expected_guild.is_some() {
                "server"
            } else {
                "DM"
            }
        ))),
        ReopenOutcome::AlreadyOpen => Err(user_error(format!("Card #{card_id} is already open."))),
        ReopenOutcome::NotAuthorized { .. } => Err(user_error(
            "Only the card's creator or a bot admin can reopen this card.",
        )),
        ReopenOutcome::Reopened(view) => {
            let mut note = String::new();
            if let Some(msg_id) = view.card.message_id {
                let draft = ui::render_card(&view);
                if let Err(err) = draft
                    .edit(
                        &ctx.http,
                        ChannelId::new(view.card.channel_id),
                        MessageId::new(msg_id),
                    )
                    .await
                {
                    warn!(
                        card_id,
                        message_id = msg_id,
                        "couldn't edit reopened card message: {err:#}"
                    );
                    note = " (The original Discord message could not be edited.)".to_string();
                }
            }
            info!(
                card_id,
                actor = actor_id,
                "reopened interactive card via tool"
            );
            Ok(format!(
                "Reopened card #{card_id} (\"{}\").{note}",
                view.card.title
            ))
        }
    }
}

async fn run_list(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let include_closed = args
        .get("include_closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 25) as usize)
        .unwrap_or(15);
    let guild_id = asker.guild.map(|g| g.get());
    let channel_id = asker.channel.get();
    let cards = ctx
        .db
        .call(move |conn| {
            Ok(store::list_cards(
                conn,
                guild_id,
                channel_id,
                include_closed,
                limit,
            )?)
        })
        .await?;
    if cards.is_empty() {
        return Ok(if include_closed {
            "No interactive cards found here.".to_string()
        } else {
            "No open interactive cards found here (pass `include_closed: true` to see closed ones)."
                .to_string()
        });
    }
    let lines: Vec<String> = cards
        .into_iter()
        .map(|c| {
            let status = if c.closed { "closed" } else { "open" };
            let link = c
                .message_id
                .map(|mid| {
                    format!(
                        " — {}",
                        message_link(
                            c.guild_id.map(GuildId::new),
                            ChannelId::new(c.channel_id),
                            MessageId::new(mid),
                        )
                    )
                })
                .unwrap_or_default();
            format!(
                "- #{} [{} · {}] \"{}\" (by <@{}>, {} responses from {} users){link}",
                c.id,
                c.kind.as_str(),
                status,
                c.title,
                c.creator_id,
                c.response_count,
                c.unique_respondents
            )
        })
        .collect();
    Ok(lines.join("\n"))
}

/// Validates and normalizes `create_interactive_card` arguments into a [`NewCard`].
pub(crate) fn parse_create_args(
    args: &Value,
    guild_id: Option<u64>,
    channel_id: u64,
    creator_id: u64,
    created_at: i64,
) -> std::result::Result<NewCard, String> {
    let kind_raw = args["kind"].as_str().unwrap_or_default();
    let kind = CardKind::parse(kind_raw).ok_or_else(|| {
        "`kind` must be one of \"poll\", \"rsvp\", \"checklist\", \"counter\", \"reveal\", or \"teams\"."
            .to_string()
    })?;

    let title = args["title"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if title.is_empty() {
        return Err("`title` cannot be empty.".to_string());
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!(
            "`title` is over {MAX_TITLE_CHARS} characters; shorten it."
        ));
    }

    let description = match args.get("description") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let text = v
                .as_str()
                .ok_or_else(|| "`description` must be a string.".to_string())?
                .trim();
            if text.is_empty() {
                None
            } else if text.chars().count() > MAX_DESCRIPTION_CHARS {
                return Err(format!(
                    "`description` is over {MAX_DESCRIPTION_CHARS} characters; shorten it."
                ));
            } else {
                Some(text.to_string())
            }
        }
    };

    let options = match kind {
        CardKind::Rsvp => RSVP_OPTIONS.iter().map(|s| (*s).to_string()).collect(),
        CardKind::Poll => parse_options(
            args,
            MIN_POLL_OPTIONS,
            MAX_POLL_OPTIONS,
            MAX_OPTION_CHARS,
            "poll",
        )?,
        CardKind::Checklist => parse_options(
            args,
            MIN_CHECKLIST_ITEMS,
            MAX_CHECKLIST_ITEMS,
            MAX_OPTION_CHARS,
            "checklist",
        )?,
        CardKind::Counter => parse_options(
            args,
            MIN_COUNTER_ITEMS,
            MAX_COUNTER_ITEMS,
            MAX_OPTION_CHARS,
            "counter",
        )?,
        CardKind::Reveal => parse_options(
            args,
            MIN_REVEAL_PAGES,
            MAX_REVEAL_PAGES,
            MAX_REVEAL_PAGE_CHARS,
            "reveal",
        )?,
        CardKind::Teams => parse_options(
            args,
            MIN_TEAMS_OPTIONS,
            MAX_TEAMS_OPTIONS,
            MAX_OPTION_CHARS,
            "teams",
        )?,
    };

    let multi_select = matches!(kind, CardKind::Poll | CardKind::Teams)
        && args
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let anonymous = kind == CardKind::Poll
        && args
            .get("anonymous")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let max_per_option = match args.get("capacity") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let cap = parse_positive_int(v)
                .ok_or_else(|| "`capacity` must be a positive integer.".to_string())?;
            if cap > i64::from(MAX_CAPACITY) {
                return Err(format!("`capacity` can be at most {MAX_CAPACITY}."));
            }
            if matches!(kind, CardKind::Rsvp | CardKind::Teams) {
                Some(cap as u32)
            } else {
                None
            }
        }
    };

    Ok(NewCard {
        guild_id,
        channel_id,
        creator_id,
        kind,
        title,
        description,
        options,
        multi_select,
        anonymous,
        max_per_option,
        created_at,
    })
}

fn parse_options(
    args: &Value,
    min: usize,
    max: usize,
    max_chars: usize,
    kind_name: &str,
) -> std::result::Result<Vec<String>, String> {
    let raw = args
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("A {kind_name} card requires an `options` array."))?;
    if !(min..=max).contains(&raw.len()) {
        return Err(format!(
            "A {kind_name} card takes {min} to {max} options, not {}.",
            raw.len()
        ));
    }
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let text = entry
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if text.is_empty() {
            return Err("Every entry in `options` must be a non-empty string.".to_string());
        }
        if text.chars().count() > max_chars {
            return Err(format!(
                "An entry in `options` is over {max_chars} characters; shorten it."
            ));
        }
        out.push(text);
    }
    Ok(out)
}

fn parse_card_id(args: &Value) -> std::result::Result<i64, String> {
    let val = &args["card_id"];
    parse_positive_int(val).ok_or_else(|| "`card_id` must be a positive integer.".to_string())
}

fn parse_positive_int(value: &Value) -> Option<i64> {
    let n = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))?;
    (n > 0).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_poll_rsvp_and_checklist() {
        let poll = parse_create_args(
            &json!({
                "kind": "poll",
                "title": "Pizza or ramen?",
                "description": "  Friday dinner  ",
                "options": ["Pizza", "Ramen"],
                "multi_select": true,
                "anonymous": true,
            }),
            Some(1),
            2,
            3,
            100,
        )
        .unwrap();
        assert_eq!(poll.kind, CardKind::Poll);
        assert_eq!(poll.description.as_deref(), Some("Friday dinner"));
        assert!(poll.multi_select);
        assert!(poll.anonymous);
        assert_eq!(poll.max_per_option, None);

        // RSVP ignores passed options and enforces fixed 3 options + Going capacity.
        let rsvp = parse_create_args(
            &json!({
                "kind": "rsvp",
                "title": "Board games",
                "options": ["Ignored"],
                "capacity": 6,
            }),
            None,
            2,
            3,
            100,
        )
        .unwrap();
        assert_eq!(rsvp.kind, CardKind::Rsvp);
        assert_eq!(rsvp.options, vec!["Going", "Maybe", "Can't make it"]);
        assert_eq!(rsvp.max_per_option, Some(6));

        // Checklist allows 1..=10 items.
        let checklist = parse_create_args(
            &json!({
                "kind": "checklist",
                "title": "Party supplies",
                "options": ["Snacks"],
            }),
            Some(1),
            2,
            3,
            100,
        )
        .unwrap();
        assert_eq!(checklist.kind, CardKind::Checklist);
        assert_eq!(checklist.options, vec!["Snacks"]);
    }

    #[test]
    fn rejects_invalid_create_and_close_args() {
        // Bad kind
        assert!(parse_create_args(&json!({"kind": "quiz", "title": "Hi"}), None, 1, 1, 0).is_err());
        // Empty title
        assert!(
            parse_create_args(&json!({"kind": "rsvp", "title": "   "}), None, 1, 1, 0).is_err()
        );
        // Poll option count bounds (2..=8)
        assert!(
            parse_create_args(
                &json!({"kind": "poll", "title": "Q", "options": ["Only one"]}),
                None,
                1,
                1,
                0
            )
            .is_err()
        );
        assert!(
            parse_create_args(
                &json!({"kind": "poll", "title": "Q", "options": vec!["x"; 9]}),
                None,
                1,
                1,
                0
            )
            .is_err()
        );
        // Checklist option count bounds (1..=10)
        assert!(
            parse_create_args(
                &json!({"kind": "checklist", "title": "L", "options": []}),
                None,
                1,
                1,
                0
            )
            .is_err()
        );
        assert!(
            parse_create_args(
                &json!({"kind": "checklist", "title": "L", "options": vec!["x"; 11]}),
                None,
                1,
                1,
                0
            )
            .is_err()
        );
        // Non-positive capacity
        assert!(
            parse_create_args(
                &json!({"kind": "rsvp", "title": "E", "capacity": 0}),
                None,
                1,
                1,
                0
            )
            .is_err()
        );

        // Card ID accepts number or stringified number, rejects <= 0
        assert_eq!(parse_card_id(&json!({"card_id": 15})).unwrap(), 15);
        assert_eq!(parse_card_id(&json!({"card_id": " 15 "})).unwrap(), 15);
        assert!(parse_card_id(&json!({"card_id": 0})).is_err());
        assert!(parse_card_id(&json!({"card_id": -3})).is_err());
        assert!(parse_card_id(&json!({})).is_err());
    }
}
