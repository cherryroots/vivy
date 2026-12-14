//! Chat tools for creating and closing interactive Components V2 cards.

use chrono::Utc;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::store::{
    self, Card, CardKind, CardState, CardView, CloseOutcome, NewCard, RSVP_OPTIONS,
};
use super::ui;
use crate::ai::ToolDef;
use crate::core::{Asker, BotCtx, Result, user_error};
use crate::util::discord::{ChannelId, MessageId, message_link};

pub const CREATE_TOOL: &str = "create_interactive_card";
pub const CLOSE_TOOL: &str = "close_interactive_card";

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
            description: "Posts a live, interactive Components V2 card directly into this channel: \
\"poll\" (2-8 options, progress bars, optional multi-select/anonymous), \
\"rsvp\" (Going/Maybe/Can't make it, optional Going capacity), \
\"checklist\" (1-10 claimable items), \
\"counter\" (1-6 live +/- scoreboards/tallies with creator/admin Reset), \
\"reveal\" (1 hidden spoiler/answer with Reveal/Hide toggle, OR 2-12 browsable pages with Prev/Next), \
or \"teams\" (2-8 joinable teams/roles with optional per-group capacity and multi-role mode). \
For quick native Discord polls with an automatic expiry timer, prefer `create_poll`; use `create_interactive_card(kind=\"poll\")` when you want anonymous voting, manual close/reopen, or a live visual card. \
The card posts immediately; keep your chat reply short and don't repeat its contents.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["poll", "rsvp", "checklist", "counter", "reveal", "teams"],
                        "description": "Card type: \"poll\", \"rsvp\", \"checklist\", \"counter\", \"reveal\", or \"teams\"."
                    },
                    "title": {
                        "type": "string",
                        "description": "Card title, question, or headline (at most 200 characters)."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional extra details, event time, riddle prompt, or instructions (at most 1000 characters)."
                    },
                    "options": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "2-8 choices for \"poll\", 1-10 items for \"checklist\", 1-6 labels for \"counter\", 1 spoiler or 2-12 pages (up to 1800 chars each) for \"reveal\", 2-8 group names for \"teams\". Ignored for \"rsvp\"."
                    },
                    "multi_select": {
                        "type": "boolean",
                        "description": "For \"poll\" or \"teams\": allow picking multiple options/roles. Default false."
                    },
                    "anonymous": {
                        "type": "boolean",
                        "description": "For \"poll\": hide voter names on the card. Default false."
                    },
                    "capacity": {
                        "type": "integer",
                        "description": "For \"rsvp\" (Going cap) or \"teams\" (per-team/role cap): optional positive integer limit."
                    }
                },
                "required": ["kind", "title"],
            }),
        },
        ToolDef {
            name: CLOSE_TOOL,
            description: "Closes an interactive card by its card_id, locking its buttons and showing the final tally. Only the card's creator or a bot admin can close it.",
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
    ]
}

pub async fn run(ctx: &BotCtx, asker: &Asker, name: &str, args: &Value) -> Result<String> {
    match name {
        CREATE_TOOL => run_create(ctx, asker, args).await,
        CLOSE_TOOL => run_close(ctx, asker, args).await,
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
    Ok(format!(
        "Posted {} card #{card_id} ({link}). The interactive card is already visible in the channel — keep your reply short and don't repeat the card's title or options.",
        new_card.kind.as_str()
    ))
}

async fn run_close(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let card_id = parse_card_id(args).map_err(user_error)?;
    let expected_guild = asker.guild.map(|g| g.get());
    let expected_channel = asker.channel.get();
    let actor_id = asker.user.get();
    let is_admin = ctx.is_admin(asker.user);
    let now = Utc::now().timestamp();

    let lock = super::card_lock(card_id);
    let _card_guard = lock.lock().await;

    let outcome = ctx
        .db
        .call(move |conn| {
            Ok(store::close_card(
                conn,
                card_id,
                expected_guild,
                expected_channel,
                None,
                actor_id,
                is_admin,
                now,
            )?)
        })
        .await?;

    match outcome {
        CloseOutcome::NotFound => Err(user_error(format!(
            "No interactive card with ID #{card_id}."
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
