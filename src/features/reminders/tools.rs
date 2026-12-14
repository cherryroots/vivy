//! Reminder tools for chat: "@Vivy remind me to stretch every... no, in an hour" works in a
//! normal conversation, because the model can call these.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};

use super::store::{self, NewReminder, Reschedule};
use super::ui::MAX_REMINDER_MESSAGE_CHARS;
use crate::ai::ToolDef;
use crate::core::{Asker, BotCtx, Result, settings, user_error};
use crate::util::schedule as parse;

pub fn defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "reminders",
        description: "Creates or manages the asker's pending reminders in this server (or DM), once or repeating. Actions: `create` (needs `when`, `message`), `list` (pending reminders soonest first with IDs), `edit` (in place; needs `id` + `when` and/or `message`; keeps ID, channel, pictures, and omitted fields; a new `when` replaces the whole schedule—one-off clears repeat), `cancel` (needs `id`; stops repeating ones).",
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "edit", "cancel"],
                    "description": "Operation to perform."
                },
                "id": {
                    "type": "integer",
                    "description": "Reminder ID from `action: \"list\"` (required for edit/cancel)."
                },
                "when": {
                    "type": "string",
                    "description": "When in English: \"in 2h30m\", \"in an hour and a half\", \"at 16:30 CET\", \"tomorrow at 9am\", \"tomorrow evening\", \"tonight\", \"this friday\", \"next week\", \"on the 15th\", \"march 3\", \"on 2026-12-24 at noon\"; repeating: \"every day at 9:00\", \"every weekday at 8:30\", \"every monday\", \"every other week\", \"every 2 hours\". Rules: clock times need minutes or am/pm (\"7:00\"/\"7pm\", never \"7\"); one weekday per repeat; one time per reminder. Zone-less times use the asker's timezone."
                },
                "message": {
                    "type": "string",
                    "description": "What to remind them of (required for create; optional on edit)."
                }
            },
            "required": ["action"],
        }),
    }]
}

/// Runs a tool. Returns whether a reminder was added or removed (the scheduler must wake),
/// and the text for the model.
pub async fn run(ctx: &BotCtx, asker: &Asker, name: &str, args: &Value) -> Result<(bool, String)> {
    let zone = settings::timezone(&ctx.db, asker.user).await?;
    let home = zone.unwrap_or(Tz::UTC);
    let user = asker.user.get();
    let guild = asker.guild.map(|g| g.get());
    let action = match name {
        "reminders" => args["action"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                user_error("`action` is required (one of: create, list, edit, cancel).")
            })?,
        "create_reminder" => "create",
        "list_reminders" => "list",
        "edit_reminder" => "edit",
        "cancel_reminder" => "cancel",
        _ => return Err(user_error(format!("reminders has no tool named {name}"))),
    };
    match action {
        "create" => {
            let when = args["when"].as_str().unwrap_or_default();
            let message = validate_message(args["message"].as_str().unwrap_or_default())?;
            let Reschedule { fire_at, repeat } = reschedule(when, home)?;
            let new = NewReminder {
                user_id: user,
                channel_id: asker.channel.get(),
                guild_id: guild,
                message,
                fire_at,
                created_at: Utc::now().timestamp(),
                source_message_id: Some(asker.message.get()),
                missing_images: 0,
                images: Vec::new(),
                repeat: repeat.clone(),
            };
            let id = ctx.db.call(move |conn| Ok(store::add(conn, &new)?)).await?;
            let mut text = format!(
                "Reminder {id} set for {}. In Discord, <t:{fire_at}:f> shows that time to each reader.",
                local(fire_at, home)
            );
            if let Some(repeat) = repeat {
                text.push_str(&format!(" It repeats {repeat}, until it's cancelled."));
            }
            if zone.is_none() {
                text.push_str(" The asker has no timezone set, so times were read as UTC; they can set one with /timezone.");
            }
            Ok((true, text))
        }
        "list" => {
            let list = ctx
                .db
                .call(move |conn| Ok(store::list_pending_in_scope(conn, user, guild)?))
                .await?;
            if list.is_empty() {
                return Ok((false, "No pending reminders.".to_string()));
            }
            let lines: Vec<String> = list
                .iter()
                .map(|r| {
                    let repeat = match &r.repeat {
                        Some(repeat) => format!(" (repeats {repeat})"),
                        None => String::new(),
                    };
                    format!(
                        "ID {}: {}{repeat}: {}",
                        r.id,
                        local(r.fire_at, home),
                        r.message
                    )
                })
                .collect();
            Ok((false, lines.join("\n")))
        }
        "edit" => {
            let id = id_arg(args)?;
            let message = match args["message"].as_str() {
                Some(raw) => Some(validate_message(raw)?),
                None => None,
            };
            let when = match args["when"].as_str() {
                Some(when) => Some(reschedule(when, home)?),
                None => None,
            };
            if message.is_none() && when.is_none() {
                return Err(user_error("Give a new `when`, a new `message`, or both."));
            }
            let (new_message, new_when) = (message.clone(), when.clone());
            // The reminder as it was, to answer with what changed. Scoped to this server
            // (or DM) so a reminder from another server or DM can't be probed or altered.
            let before = ctx
                .db
                .call(move |conn| {
                    let before = store::list_pending_in_scope(conn, user, guild)?
                        .into_iter()
                        .find(|r| r.id == id);
                    if before.is_some() {
                        store::edit_pending_in_scope(
                            conn,
                            id,
                            user,
                            guild,
                            new_message.as_deref(),
                            new_when.as_ref(),
                        )?;
                    }
                    Ok(before)
                })
                .await?;
            let Some(before) = before else {
                return Err(user_error(format!(
                    "The asker has no pending reminder {id}."
                )));
            };
            let message = message.unwrap_or(before.message);
            let (fire_at, repeat) = match &when {
                Some(when) => (when.fire_at, when.repeat.clone()),
                None => (before.fire_at, before.repeat.clone()),
            };
            let mut text = format!(
                "Reminder {id} is now set for {}: {message}. In Discord, <t:{fire_at}:f> shows that time to each reader.",
                local(fire_at, home)
            );
            match (&repeat, &before.repeat) {
                (Some(repeat), _) => text.push_str(&format!(" It repeats {repeat}.")),
                (None, Some(old)) => {
                    text.push_str(&format!(" It no longer repeats (it was {old})."));
                }
                (None, None) => {}
            }
            if when.is_some() && zone.is_none() {
                text.push_str(" The asker has no timezone set, so times were read as UTC; they can set one with /timezone.");
            }
            Ok((true, text))
        }
        "cancel" => {
            let id = id_arg(args)?;
            let deleted = ctx
                .db
                .call(move |conn| Ok(store::delete_pending_in_scope(conn, id, user, guild)?))
                .await?;
            if deleted {
                Ok((true, format!("Reminder {id} deleted.")))
            } else {
                Err(user_error(format!(
                    "The asker has no pending reminder {id}."
                )))
            }
        }
        other => Err(user_error(format!(
            "Unknown reminders action {other:?} (use create, list, edit, or cancel)."
        ))),
    }
}

/// Trims and validates reminder text length.
fn validate_message(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(user_error("`message` is empty."));
    }
    if trimmed.chars().count() > MAX_REMINDER_MESSAGE_CHARS {
        return Err(user_error(format!(
            "Reminder text is too long (max {MAX_REMINDER_MESSAGE_CHARS} characters)."
        )));
    }
    Ok(trimmed.to_string())
}

/// Reads a `when` like "tomorrow at 9am" or "every monday" into when it's next due and how
/// it repeats (`None` for a one-off). A time that has already passed is an error.
fn reschedule(when: &str, home: Tz) -> Result<Reschedule> {
    let parsed = parse::parse_when(when).map_err(user_error)?;
    let fire_at = parse::resolve(&parsed, Utc::now(), home)
        .map_err(user_error)?
        .timestamp();
    let repeat = match &parsed {
        parse::When::Every(repeat) => Some(parse::describe_repeat(repeat, home)),
        _ => None,
    };
    Ok(Reschedule { fire_at, repeat })
}

/// The reminder ID. Models sometimes send it as text ("12"), so that's read too.
fn id_arg(args: &Value) -> Result<i64> {
    let id = &args["id"];
    id.as_i64()
        .or_else(|| id.as_str().and_then(|s| s.trim().parse().ok()))
        .ok_or_else(|| user_error("`id` must be a number from `reminders` (`action: \"list\"`)."))
}

/// "2026-10-10 09:00 Europe/Oslo"
fn local(timestamp: i64, zone: Tz) -> String {
    let time = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
    format!(
        "{} {}",
        time.with_timezone(&zone).format("%Y-%m-%d %H:%M"),
        zone.name()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schema_exposes_unified_reminders_tool() {
        let tools = defs();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, "reminders");
        assert!(!tool.description.is_empty());
        assert_eq!(tool.parameters["type"], "object");
        let props = tool.parameters["properties"].as_object().unwrap();
        for key in ["action", "id", "when", "message"] {
            assert!(props.contains_key(key), "missing property {key}");
        }
        assert_eq!(
            props["action"]["enum"],
            json!(["create", "list", "edit", "cancel"])
        );
        assert_eq!(tool.parameters["required"], json!(["action"]));
    }

    #[test]
    fn ids_as_numbers_or_text() {
        assert_eq!(id_arg(&json!({"id": 12})).unwrap(), 12);
        assert_eq!(id_arg(&json!({"id": " 12 "})).unwrap(), 12);
        assert!(id_arg(&json!({"id": "twelve"})).is_err());
        assert!(id_arg(&json!({})).is_err());
    }

    #[test]
    fn reschedule_sets_or_clears_the_repeat() {
        let daily = reschedule("every day at 9:00", Tz::UTC).unwrap();
        assert_eq!(daily.repeat.as_deref(), Some("every day at 9:00 UTC"));
        assert!(daily.fire_at > Utc::now().timestamp());
        let once = reschedule("in 2h", Tz::UTC).unwrap();
        assert_eq!(once.repeat, None);
        // A time that has passed, or no time at all.
        assert!(reschedule("on 2020-01-01 at noon", Tz::UTC).is_err());
        assert!(reschedule("whenever", Tz::UTC).is_err());
    }

    #[test]
    fn validate_message_enforces_non_empty_and_max_length() {
        assert!(validate_message("   ").is_err());
        assert_eq!(validate_message("  stretch  ").unwrap(), "stretch");
        assert!(validate_message(&"a".repeat(MAX_REMINDER_MESSAGE_CHARS)).is_ok());
        assert!(validate_message(&"a".repeat(MAX_REMINDER_MESSAGE_CHARS + 1)).is_err());
    }
}
