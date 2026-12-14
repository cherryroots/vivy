//! What reminders look like in Discord: message texts, buttons, the delete menu, and the
//! button IDs.

use twilight_model::channel::message::component::{ButtonStyle, Component};

use crate::util::discord::{
    Draft, Modal, TextBox, UserId, button, buttons, menu, menu_option, menu_row, ping_users,
};

use chrono::DateTime;
use chrono_tz::Tz;

use super::store::{Reminder, Summary};
use crate::util::schedule as parse;
use crate::util::{count, shorten};

/// The snooze buttons under a delivered reminder that add a fixed time: (label, minutes).
/// "Pick a time…" comes after them. The labels are short so they fit one row on a phone.
const SNOOZES: [(&str, i64); 2] = [("10 min", 10), ("1 hour", 60)];
/// Discord's maximum message length in Unicode characters.
const MAX_MESSAGE_CHARS: usize = 2000;
/// Maximum length of a reminder's own text, leaving comfortable room for the ping,
/// link, repeat, and confirmation/snooze footers inside Discord's 2,000-character limit.
pub const MAX_REMINDER_MESSAGE_CHARS: usize = 1500;

/// Every button, menu and modal this feature makes. The ID text is built and parsed only
/// here.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// The `/reminders` delete menu. The reminder ID is the selected value.
    Delete,
    /// A snooze button on a delivered reminder: `minutes` from now. (Older messages also
    /// have one with 1440 minutes, a day; those buttons still work.)
    Snooze { id: i64, minutes: i64 },
    /// "Pick a time…": opens the modal to type a time.
    AskSnooze { id: i64 },
    /// The snooze modal.
    SnoozeTo { id: i64 },
    /// The Cancel button under the "I'll remind you" reply.
    Cancel { id: i64 },
}

impl Action {
    pub fn custom_id(&self) -> String {
        match self {
            Action::Delete => "reminders:delete".to_string(),
            Action::Snooze { id, minutes } => format!("reminders:snooze:{id}:{minutes}"),
            Action::AskSnooze { id } => format!("reminders:asksnooze:{id}"),
            Action::SnoozeTo { id } => format!("reminders:snoozeto:{id}"),
            Action::Cancel { id } => format!("reminders:cancel:{id}"),
        }
    }

    /// Parses what the dispatcher passes on: the ID without the `reminders:` prefix.
    pub fn parse(action: &str) -> Option<Action> {
        let parts: Vec<&str> = action.split(':').collect();
        match parts.as_slice() {
            ["delete"] => Some(Action::Delete),
            ["snooze", id, minutes] => Some(Action::Snooze {
                id: id.parse().ok()?,
                minutes: minutes.parse().ok()?,
            }),
            ["asksnooze", id] => Some(Action::AskSnooze {
                id: id.parse().ok()?,
            }),
            ["snoozeto", id] => Some(Action::SnoozeTo {
                id: id.parse().ok()?,
            }),
            ["cancel", id] => Some(Action::Cancel {
                id: id.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// The reply after setting a reminder. `repeat` is how a recurring one repeats.
pub fn confirmation(
    fire_at: i64,
    message: &str,
    repeat: Option<&str>,
    zone_hint: bool,
    images: usize,
    skipped: &[String],
    hit_storage_limit: bool,
) -> String {
    let mut text = match repeat {
        Some(repeat) => format!(
            "I'll remind you {repeat}, starting <t:{fire_at}:R> (<t:{fire_at}:f>): {}",
            shorten(message, 1400)
        ),
        None => format!(
            "I'll remind you <t:{fire_at}:R> (<t:{fire_at}:f>): {}",
            shorten(message, 1500)
        ),
    };
    if images > 0 {
        text.push_str(&format!(" (with {})", count(images, "image")));
    }
    if zone_hint {
        text.push_str(match repeat {
            // A repeat saves its zone, so setting one later doesn't move this reminder.
            Some(_) => "\n-# This repeats at UTC time because you have no timezone set. Run `/timezone`, then set it again.",
            None => "\n-# Times without a timezone are read as UTC. Set yours with `/timezone`.",
        });
    }
    if !skipped.is_empty() {
        let prefix = "\n-# Couldn't save ";
        let suffix = if hit_storage_limit {
            " (reminders store up to 25 MiB of images), so the reminder will link to your message instead."
        } else {
            ", so the reminder will link to your message instead."
        };
        let used = text.chars().count();
        let overhead = prefix.chars().count() + suffix.chars().count();
        let room = MAX_MESSAGE_CHARS.saturating_sub(used + overhead);
        if room >= 10 {
            let names = shorten(&skipped.join(", "), room);
            text.push_str(&format!("{prefix}{names}{suffix}"));
        } else {
            let fallback = format!("{prefix}{}{suffix}", count(skipped.len(), "image"));
            if used + fallback.chars().count() <= MAX_MESSAGE_CHARS {
                text.push_str(&fallback);
            }
        }
    }
    text
}

/// The Cancel button under the "I'll remind you" reply. Only the reminder's owner can use it.
pub fn cancel_button(id: i64) -> Component {
    buttons(vec![button(
        Action::Cancel { id }.custom_id(),
        "Cancel",
        ButtonStyle::Secondary,
    )])
}

/// The delivered reminder: pings only its owner, links to the message that set it, and
/// carries its images and snooze buttons. With `with_images` false the images are left off
/// (used when Discord refused the upload) and counted in the "missing" hint instead. `zone`
/// is the owner's timezone, so a repeat reads "every day at 9:00" without the zone's name.
pub fn fired_message(reminder: &Reminder, now: i64, with_images: bool, zone: Tz) -> Draft {
    let set = match reminder.source_message_id {
        Some(message) => {
            let guild = reminder
                .guild_id
                .map_or("@me".to_string(), |id| id.to_string());
            // The <> around the link stops Discord from showing a preview of it.
            format!(
                "[Reminder set](<https://discord.com/channels/{guild}/{}/{message}>)",
                reminder.channel_id
            )
        }
        None => "Reminder set".to_string(),
    };
    let prefix = format!("<@{}> ⏰ ", reminder.user_id);
    let mut footer = format!("\n-# {set} <t:{}:f>", reminder.created_at);
    // Say so when it's late, for example after the bot was offline.
    if now - reminder.fire_at > 5 * 60 {
        footer.push_str(&format!(", due <t:{}:R>", reminder.fire_at));
    }
    if let Some(repeat) = &reminder.repeat {
        footer.push_str(&format!(
            " · 🔁 {}",
            parse::repeat_for_display(repeat, zone)
        ));
    }
    let mut missing = reminder.missing_images as usize;
    if !with_images {
        missing += reminder.images.len();
    }
    match missing {
        0 => {}
        1 => footer.push_str(" · [image missing]"),
        n => footer.push_str(&format!(" · [{n} images missing]")),
    }
    let overhead = prefix.chars().count() + footer.chars().count();
    let room = MAX_MESSAGE_CHARS.saturating_sub(overhead);
    let body = if room == 0 {
        String::new()
    } else {
        shorten(&reminder.message, room)
    };
    let mut content = format!("{prefix}{body}{footer}");
    if content.chars().count() > MAX_MESSAGE_CHARS {
        content = shorten(&content, MAX_MESSAGE_CHARS);
    }

    let id = reminder.id;
    let snooze =
        |action: Action, label: &str| button(action.custom_id(), label, ButtonStyle::Secondary);
    let mut row: Vec<_> = SNOOZES
        .iter()
        .map(|&(label, minutes)| snooze(Action::Snooze { id, minutes }, label))
        .collect();
    row.push(snooze(Action::AskSnooze { id }, "Pick a time…"));

    let mut message = Draft::new()
        .content(content)
        .allowed_mentions(ping_users([UserId::new(reminder.user_id)]))
        .components(vec![buttons(row)]);
    if !with_images {
        return message;
    }
    for image in &reminder.images {
        message = message.file(image.filename.clone(), image.data.clone());
    }
    message
}

/// The modal behind "Pick a time…".
pub fn snooze_modal(id: i64) -> Modal {
    let input = TextBox::short("when")
        .placeholder("in 30m, at 18:00, tomorrow at 9am, friday")
        .max_length(100)
        .required(true);
    Modal::new(Action::SnoozeTo { id }.custom_id(), "Snooze until…").input("When?", input)
}

/// The delivered reminder's text after a snooze button was pressed.
pub fn snoozed(original: &str, until: i64) -> String {
    with_line(original, &format!("😴 Snoozed until <t:{until}:f>"))
}

/// The "I'll remind you" reply after its Cancel button was pressed.
pub fn cancelled(original: &str) -> String {
    with_line(original, "❌ Cancelled")
}

/// `original` with a small line under it. Discord allows 2000 characters, so the original is
/// cut to leave room for the line.
fn with_line(original: &str, line: &str) -> String {
    let line = format!("\n-# {line}");
    let room = 2000 - line.chars().count();
    format!("{}{line}", shorten(original, room))
}

/// The `/reminders` list, with a menu to delete one. Discord menus hold at most 25 options.
/// `note` goes first, like "✅ Reminder deleted." after a delete. `zone` is the viewer's
/// timezone, for the menu (its descriptions can't show Discord's `<t:>` times) and for how
/// repeats read.
pub fn list_message(
    reminders: &[Summary],
    note: Option<&str>,
    zone: Tz,
) -> (String, Vec<Component>) {
    let mut text = note.map(|note| format!("{note}\n")).unwrap_or_default();
    if reminders.is_empty() {
        text.push_str("You have no pending reminders.");
        return (text, Vec::new());
    }

    let total = reminders.len();
    let max_options = total.min(25);
    text.push_str("**Your reminders**\n");
    let mut shown_count = 0;
    for (n, reminder) in reminders[..max_options].iter().enumerate() {
        let images = match reminder.image_count {
            0 => String::new(),
            1 => " (1 image)".to_string(),
            n => format!(" ({n} images)"),
        };
        let repeat = match &reminder.repeat {
            Some(repeat) => format!(" 🔁 {}", parse::repeat_for_display(repeat, zone)),
            None => String::new(),
        };
        // The day and time too, not only "in 3 days".
        let line = format!(
            "{}. <t:{}:R> (<t:{}:f>){repeat}: {}{images}\n",
            n + 1,
            reminder.fire_at,
            reminder.fire_at,
            shorten(&reminder.message, 60)
        );
        // Reserve room for the truncation footer if more reminders remain after this row.
        let footer_len = if n + 1 < total {
            format!("-# Showing the first {} of {total}.", n + 1)
                .chars()
                .count()
        } else {
            0
        };
        if shown_count > 0
            && text.chars().count() + line.chars().count() + footer_len > MAX_MESSAGE_CHARS
        {
            break;
        }
        text.push_str(&line);
        shown_count += 1;
    }
    let shown = &reminders[..shown_count];
    if shown.len() < total {
        text.push_str(&format!("-# Showing the first {} of {total}.", shown.len()));
    }

    let options = shown
        .iter()
        .enumerate()
        .map(|(n, reminder)| {
            let label = shorten(&format!("{}. {}", n + 1, reminder.message), 100);
            // Two reminders with the same words are told apart by when they fire.
            let when = DateTime::from_timestamp(reminder.fire_at, 0)
                .map(|t| {
                    t.with_timezone(&zone)
                        .format("%a %Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            let description = match &reminder.repeat {
                Some(repeat) => format!("{when} · {}", parse::repeat_for_display(repeat, zone)),
                None => when,
            };
            menu_option(label, reminder.id.to_string()).description(shorten(&description, 100))
        })
        .collect::<Vec<_>>();
    let delete = menu(Action::Delete.custom_id(), options).placeholder("Delete a reminder…");
    (text, vec![menu_row(delete)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::reminders::store::Image;

    fn reminder() -> Reminder {
        Reminder {
            id: 1,
            user_id: 2,
            channel_id: 3,
            guild_id: Some(4),
            message: "check the oven".into(),
            fire_at: 1000,
            created_at: 500,
            attempts: 0,
            source_message_id: Some(5),
            missing_images: 0,
            images: vec![Image {
                filename: "a.png".into(),
                data: vec![1],
            }],
            repeat: None,
        }
    }

    /// The text the message would send.
    fn content(message: &Draft) -> String {
        let json = serde_json::to_value(message).unwrap();
        json["content"].as_str().unwrap().to_string()
    }

    #[test]
    fn fired_message_links_to_the_source() {
        let text = content(&fired_message(&reminder(), 1000, true, Tz::UTC));
        assert_eq!(
            text,
            "<@2> ⏰ check the oven\n-# [Reminder set](<https://discord.com/channels/4/3/5>) <t:500:f>"
        );

        let mut dm = reminder();
        dm.guild_id = None;
        assert!(content(&fired_message(&dm, 1000, true, Tz::UTC)).contains("/channels/@me/3/5"));

        let mut imported = reminder();
        imported.source_message_id = None;
        assert!(
            content(&fired_message(&imported, 1000, true, Tz::UTC))
                .contains("-# Reminder set <t:500:f>")
        );
    }

    #[test]
    fn fired_message_counts_missing_images() {
        let mut r = reminder();
        assert!(!content(&fired_message(&r, 1000, true, Tz::UTC)).contains("missing"));
        assert!(content(&fired_message(&r, 1000, false, Tz::UTC)).ends_with(" · [image missing]"));
        r.missing_images = 2;
        assert!(
            content(&fired_message(&r, 1000, true, Tz::UTC)).ends_with(" · [2 images missing]")
        );
        assert!(
            content(&fired_message(&r, 1000, false, Tz::UTC)).ends_with(" · [3 images missing]")
        );
    }

    #[test]
    fn snoozed_fits_in_a_message() {
        assert_eq!(snoozed("hi", 5), "hi\n-# 😴 Snoozed until <t:5:f>");
        let long = "a".repeat(2000);
        let text = snoozed(&long, 1_800_000_000);
        assert_eq!(text.chars().count(), 2000);
        assert!(text.ends_with("<t:1800000000:f>"));
    }

    #[test]
    fn recurring_reminders_say_so() {
        let mut r = reminder();
        r.repeat = Some("every monday at 9:00 UTC".into());
        assert!(
            content(&fired_message(&r, 1000, true, Tz::UTC))
                .ends_with(" · 🔁 every monday at 9:00")
        );
        let list = [Summary {
            id: 1,
            message: "trash".into(),
            fire_at: 1000,
            image_count: 0,
            repeat: r.repeat.clone(),
        }];
        let (text, rows) = list_message(&list, Some("✅ Reminder deleted."), Tz::UTC);
        assert_eq!(
            text,
            "✅ Reminder deleted.\n**Your reminders**\n1. <t:1000:R> (<t:1000:f>) 🔁 every monday at 9:00: trash\n"
        );
        assert_eq!(rows.len(), 1);
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            json[0]["components"][0]["options"][0]["description"],
            "Thu 1970-01-01 00:16 · every monday at 9:00"
        );
        let (text, rows) = list_message(&[], Some("✅ Reminder deleted."), Tz::UTC);
        assert_eq!(text, "✅ Reminder deleted.\nYou have no pending reminders.");
        assert!(rows.is_empty());
    }

    #[test]
    fn snooze_buttons() {
        let json = serde_json::to_value(fired_message(&reminder(), 1000, true, Tz::UTC)).unwrap();
        let labels: Vec<&str> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["10 min", "1 hour", "Pick a time…"]);
    }

    #[test]
    fn action_round_trip() {
        for action in [
            Action::Delete,
            Action::Snooze {
                id: 12,
                minutes: 60,
            },
            Action::AskSnooze { id: 12 },
            Action::SnoozeTo { id: 12 },
            Action::Cancel { id: 12 },
        ] {
            let id = action.custom_id();
            let rest = id.strip_prefix("reminders:").unwrap();
            assert_eq!(Action::parse(rest), Some(action));
        }
        assert_eq!(Action::parse("snooze:x:10"), None);
        assert_eq!(Action::parse("explode"), None);
    }

    #[test]
    fn list_message_stays_within_discord_limit_and_syncs_menu() {
        let reminders: Vec<Summary> = (1..=25)
            .map(|id| Summary {
                id,
                message: "a".repeat(80),
                fire_at: 1_800_000_000 + id * 60,
                image_count: 2,
                repeat: Some("every wednesday at 10:00 America/Argentina/Buenos_Aires".into()),
            })
            .collect();
        let (text, rows) = list_message(&reminders, Some("✅ Reminder deleted."), Tz::UTC);
        assert!(
            text.chars().count() <= MAX_MESSAGE_CHARS,
            "got {} chars",
            text.chars().count()
        );
        let json = serde_json::to_value(&rows).unwrap();
        let options = json[0]["components"][0]["options"].as_array().unwrap();
        let shown = options.len();
        assert!(shown > 0 && shown < 25, "expected truncation, got {shown}");
        assert!(
            text.ends_with(&format!("-# Showing the first {shown} of 25.")),
            "{text}"
        );
        assert_eq!(options[0]["value"], "1");
        assert_eq!(options[shown - 1]["value"], shown.to_string());
    }

    #[test]
    fn confirmation_caps_long_skipped_lists() {
        let long_message = "m".repeat(1500);
        let skipped: Vec<String> = (1..=20)
            .map(|i| format!("very_long_filename_{i:02}_{}.png", "x".repeat(40)))
            .collect();
        let text = confirmation(
            1_800_000_000,
            &long_message,
            Some("every monday at 9:00"),
            true,
            1,
            &skipped,
            true,
        );
        assert!(
            text.chars().count() <= MAX_MESSAGE_CHARS,
            "got {} chars",
            text.chars().count()
        );
        assert!(text.contains("25 MiB"), "{text}");
        assert!(
            text.ends_with("so the reminder will link to your message instead."),
            "{text}"
        );
    }

    #[test]
    fn fired_message_stays_within_discord_limit_with_full_footer() {
        let mut r = reminder();
        r.user_id = 1_234_567_890_123_456_789;
        r.channel_id = 1_234_567_890_123_456_789;
        r.guild_id = Some(1_234_567_890_123_456_789);
        r.source_message_id = Some(1_234_567_890_123_456_789);
        r.created_at = 1_800_000_000;
        r.fire_at = 1_800_001_000;
        r.missing_images = 3;
        r.repeat = Some("every wednesday at 10:00 America/Argentina/Buenos_Aires".into());
        r.message = "x".repeat(2500);

        // Delivered late (now > fire_at + 5 min) and with images dropped.
        let text = content(&fired_message(&r, r.fire_at + 600, false, Tz::UTC));
        assert!(
            text.chars().count() <= MAX_MESSAGE_CHARS,
            "got {} chars",
            text.chars().count()
        );
        assert!(text.contains(", due <t:1800001000:R>"), "{text}");
        assert!(text.contains(" · 🔁 "), "{text}");
        assert!(text.ends_with(" · [4 images missing]"), "{text}");
    }
}
