//! What reminders look like in Discord: message texts, buttons, paginated Components V2
//! `/reminders` manager (list + detail view + edit modal), timezone quick-pick, and IDs.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use twilight_model::channel::message::component::{
    ButtonStyle, Component, Label, TextInput, TextInputStyle,
};

use super::store::{Reminder, Summary};
use crate::util::discord::{
    Draft, Modal, TextBox, UserId, button, buttons, dashboard_back_button, dashboard_tz_button,
    emoji, menu, menu_option, menu_row, no_pings, ping_users, v2_container, v2_separator, v2_text,
};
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
/// Number of pending reminders shown per page in `/reminders`.
pub const PAGE_SIZE: usize = 10;
/// Safe ceiling for a Components V2 TextDisplay block.
const MAX_V2_TEXT: usize = 3850;
/// Accent colors for Components V2 containers (unified on `VIVY_TEAL`).
const ACCENT_ACTIVE: u32 = crate::util::discord::VIVY_TEAL;
const ACCENT_DANGER: u32 = 0xED4245;
/// Muted hint shown in `/dashboard` Reminders when the user has not set a timezone yet.
pub const UTC_HINT: &str =
    "-# Showing UTC — click 🌍 Set Timezone below (or run /timezone) to set your local time.";

/// 15 common timezones offered in `/timezone` quick-pick when unset.
pub const COMMON_TIMEZONES: [Tz; 15] = [
    Tz::UTC,
    Tz::America__Los_Angeles,
    Tz::America__Denver,
    Tz::America__Chicago,
    Tz::America__New_York,
    Tz::America__Sao_Paulo,
    Tz::Europe__London,
    Tz::Europe__Paris,
    Tz::Europe__Oslo,
    Tz::Europe__Helsinki,
    Tz::Asia__Dubai,
    Tz::Asia__Kolkata,
    Tz::Asia__Singapore,
    Tz::Asia__Tokyo,
    Tz::Australia__Sydney,
];

/// Every button, menu and modal this feature makes. The ID text is built and parsed only
/// here.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Legacy `/reminders` select menu (kept for already-open menus).
    Delete,
    /// A snooze button on a delivered reminder: `minutes` from now. (Older messages also
    /// have one with 1440 minutes, a day; those buttons still work.)
    Snooze {
        id: i64,
        minutes: i64,
    },
    /// "Pick a time…": opens the modal to type a time.
    AskSnooze {
        id: i64,
    },
    /// The snooze modal.
    SnoozeTo {
        id: i64,
    },
    /// The Cancel button under the "I'll remind you" reply.
    Cancel {
        id: i64,
    },
    /// The `[Cancel snooze]` button shown after snoozing a delivered reminder.
    CancelSnooze {
        id: i64,
    },
    /// `🛑 Stop repeating` button on a delivered recurring reminder.
    StopRepeat {
        id: i64,
        next: i64,
    },
    /// Quick-pick timezone select menu from `/timezone` when unset.
    PickTimezone,
    /// Quick-pick timezone select menu inside `/dashboard` Timezone tab.
    PickDashboardTimezone,
    /// Opens the custom timezone modal from `/dashboard` Timezone tab.
    OpenTimezoneModal,
    /// Custom timezone modal submission from `/dashboard` Timezone tab.
    SetTimezoneModal,
    /// Opens the New Reminder modal from `/dashboard` Reminders tab.
    NewModal,
    /// New Reminder modal submission from `/dashboard` Reminders tab.
    CreateModal,
    /// Paginated `/dashboard` reminders V2 manager actions.
    Page {
        page: usize,
    },
    Select {
        page: usize,
    },
    Detail {
        id: i64,
        page: usize,
    },
    DetailEdit {
        id: i64,
        page: usize,
    },
    EditModal {
        id: i64,
        page: usize,
    },
    DetailDelay {
        id: i64,
        page: usize,
    },
    DetailDeleteAsk {
        id: i64,
        page: usize,
    },
    DetailDeleteConfirm {
        id: i64,
        page: usize,
    },
}

impl Action {
    pub fn custom_id(&self) -> String {
        match self {
            Action::Delete => "reminders:delete".to_string(),
            Action::Snooze { id, minutes } => format!("reminders:snooze:{id}:{minutes}"),
            Action::AskSnooze { id } => format!("reminders:asksnooze:{id}"),
            Action::SnoozeTo { id } => format!("reminders:snoozeto:{id}"),
            Action::Cancel { id } => format!("reminders:cancel:{id}"),
            Action::CancelSnooze { id } => format!("reminders:cancelsnooze:{id}"),
            Action::StopRepeat { id, next } => format!("reminders:stoprepeat:{id}:{next}"),
            Action::PickTimezone => "reminders:tz".to_string(),
            Action::PickDashboardTimezone => "reminders:tzdash".to_string(),
            Action::OpenTimezoneModal => "reminders:tzmodal".to_string(),
            Action::SetTimezoneModal => "reminders:tzset".to_string(),
            Action::NewModal => "reminders:newmodal".to_string(),
            Action::CreateModal => "reminders:create".to_string(),
            Action::Page { page } => format!("reminders:page:{page}"),
            Action::Select { page } => format!("reminders:select:{page}"),
            Action::Detail { id, page } => format!("reminders:detail:{id}:{page}"),
            Action::DetailEdit { id, page } => format!("reminders:dedit:{id}:{page}"),
            Action::EditModal { id, page } => format!("reminders:edit:{id}:{page}"),
            Action::DetailDelay { id, page } => format!("reminders:ddelay:{id}:{page}"),
            Action::DetailDeleteAsk { id, page } => format!("reminders:ddel_ask:{id}:{page}"),
            Action::DetailDeleteConfirm { id, page } => format!("reminders:ddel_yes:{id}:{page}"),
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
            ["cancelsnooze", id] => Some(Action::CancelSnooze {
                id: id.parse().ok()?,
            }),
            ["stoprepeat", id, next] => Some(Action::StopRepeat {
                id: id.parse().ok()?,
                next: next.parse().ok()?,
            }),
            ["tz"] => Some(Action::PickTimezone),
            ["tzdash"] => Some(Action::PickDashboardTimezone),
            ["tzmodal"] => Some(Action::OpenTimezoneModal),
            ["tzset"] => Some(Action::SetTimezoneModal),
            ["newmodal"] => Some(Action::NewModal),
            ["create"] => Some(Action::CreateModal),
            ["page", page] => Some(Action::Page {
                page: page.parse().ok()?,
            }),
            ["select", page] => Some(Action::Select {
                page: page.parse().ok()?,
            }),
            ["detail", id, page] => Some(Action::Detail {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["dedit", id, page] => Some(Action::DetailEdit {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["edit", id, page] => Some(Action::EditModal {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["ddelay", id, page] => Some(Action::DetailDelay {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["ddel_ask", id, page] => Some(Action::DetailDeleteAsk {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["ddel_yes", id, page] => Some(Action::DetailDeleteConfirm {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// Formats a timezone choice with its live local time, e.g. `"Europe/Oslo — 21:15 (CEST)"`.
pub fn format_zone_label(name: &str, zone: Tz, now: DateTime<Utc>) -> String {
    let local = now.with_timezone(&zone);
    shorten(&format!("{name} — {}", local.format("%H:%M (%Z)")), 100)
}

/// Components V2 Timezone picker & viewer used by `/timezone` (no args) and `/dashboard`.
pub fn timezone_dashboard_draft(
    saved_zone: Option<Tz>,
    now: DateTime<Utc>,
    note: Option<&str>,
    show_dashboard_back: bool,
) -> Draft {
    let mut text = note.map(|n| format!("{n}\n\n")).unwrap_or_default();
    text.push_str("### 🌍 Your Timezone\n");
    match saved_zone {
        Some(tz) => {
            let local = now.with_timezone(&tz);
            text.push_str(&format!(
                "Currently set to **{}** — local time is **{}** ({}).\n\n\
                 -# Pick a common timezone below, enter any IANA zone/abbreviation, or use `/timezone` for live autocomplete.",
                tz.name(),
                local.format("%H:%M"),
                local.format("%Z"),
            ));
        }
        None => {
            text.push_str(
                "Not set yet — reminders, routines, and time references currently use **UTC**.\n\n\
                 -# Pick a common timezone below, enter any IANA zone/abbreviation, or use `/timezone` for live autocomplete.",
            );
        }
    }

    let options = COMMON_TIMEZONES.iter().map(|&tz| {
        let label = format_zone_label(tz.name(), tz, now);
        menu_option(label, tz.name()).default(saved_zone == Some(tz))
    });
    let select = menu(Action::PickDashboardTimezone.custom_id(), options)
        .placeholder("Pick a common timezone…");

    let mut row_btns = vec![
        button(
            Action::OpenTimezoneModal.custom_id(),
            "Enter Custom Zone…",
            ButtonStyle::Primary,
        )
        .emoji(emoji("✏️")),
    ];
    if show_dashboard_back {
        row_btns.push(dashboard_back_button());
    }
    let row = buttons(row_btns);

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(ACCENT_ACTIVE),
            vec![v2_text(text), v2_separator(), menu_row(select), row],
        )])
        .allowed_mentions(no_pings())
}

/// 1-field modal for entering any IANA timezone or abbreviation inside `/dashboard`.
pub fn timezone_modal(current: Option<Tz>) -> Modal {
    let mut input = TextBox::short("zone")
        .placeholder("Europe/Oslo, America/New_York, CET, PST, JST…")
        .max_length(64)
        .required(true);
    if let Some(tz) = current {
        input = input.value(tz.name());
    }
    Modal::new(Action::SetTimezoneModal.custom_id(), "Set Your Timezone")
        .input("Timezone or abbreviation", input)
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

/// The `[Cancel snooze]` button attached after snoozing a delivered reminder, preserving
/// `🛑 Stop repeating` when the delivered reminder was recurring.
pub fn cancel_snooze_button(id: i64, stop_repeat_next: Option<i64>) -> Component {
    let mut row = vec![button(
        Action::CancelSnooze { id }.custom_id(),
        "Cancel snooze",
        ButtonStyle::Secondary,
    )];
    if let Some(next) = stop_repeat_next {
        row.push(button(
            Action::StopRepeat { id, next }.custom_id(),
            "🛑 Stop repeating",
            ButtonStyle::Danger,
        ));
    }
    buttons(row)
}

/// The snooze buttons row for a delivered reminder (plus optional `🛑 Stop repeating`).
pub fn fired_buttons(id: i64, next_fire_at: Option<i64>) -> Component {
    let snooze =
        |action: Action, label: &str| button(action.custom_id(), label, ButtonStyle::Secondary);
    let mut row: Vec<_> = SNOOZES
        .iter()
        .map(|&(label, minutes)| snooze(Action::Snooze { id, minutes }, label))
        .collect();
    row.push(snooze(Action::AskSnooze { id }, "Pick a time…"));
    if let Some(next) = next_fire_at {
        row.push(button(
            Action::StopRepeat { id, next }.custom_id(),
            "🛑 Stop repeating",
            ButtonStyle::Danger,
        ));
    }
    buttons(row)
}

/// The delivered reminder: pings only its owner, links to the message that set it, and
/// carries its images and snooze buttons (plus `· next <t:next:R>` and `🛑 Stop repeating`
/// for recurring reminders). With `with_images` false the images are left off (used when
/// Discord refused the upload) and counted in the "missing" hint instead.
pub fn fired_message(
    reminder: &Reminder,
    now: i64,
    with_images: bool,
    zone: Tz,
    next_fire_at: Option<i64>,
) -> Draft {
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
        if let Some(next) = next_fire_at {
            footer.push_str(&format!(" · next <t:{next}:R>"));
        }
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

    let mut message = Draft::new()
        .content(content)
        .allowed_mentions(ping_users([UserId::new(reminder.user_id)]))
        .components(vec![fired_buttons(reminder.id, next_fire_at)]);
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

/// Pre-filled `When` string for the Edit Reminder modal.
pub fn editable_when(summary: &Summary, zone: Tz) -> String {
    match &summary.repeat {
        Some(repeat) => parse::repeat_for_display(repeat, zone),
        None => DateTime::from_timestamp(summary.fire_at, 0)
            .map(|t| t.with_timezone(&zone).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default(),
    }
}

/// 2-field modal (`When` + `Message`) for editing a pending reminder from `/reminders`.
pub fn edit_modal(summary: &Summary, page: usize, zone: Tz) -> Modal {
    let when_value = shorten(&editable_when(summary, zone), 100);
    let message_value = shorten(&summary.message, MAX_REMINDER_MESSAGE_CHARS);

    let mut modal = Modal::new(
        Action::EditModal {
            id: summary.id,
            page,
        }
        .custom_id(),
        "Edit Reminder",
    )
    .input(
        "When (leave unchanged to keep current time)",
        TextBox::short("when")
            .placeholder("in 2h, tomorrow at 9am, every monday at 9:00")
            .value(when_value)
            .max_length(100)
            .required(false),
    );

    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let message_input = TextInput {
        id: None,
        custom_id: "message".to_string(),
        label: None,
        max_length: Some(MAX_REMINDER_MESSAGE_CHARS as u16),
        min_length: Some(1),
        placeholder: Some("What should I remind you about?".to_string()),
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: Some(message_value),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Message".to_string(),
        description: None,
        component: Box::new(Component::TextInput(message_input)),
    }));
    modal
}

/// The delivered reminder's text after a snooze button was pressed.
pub fn snoozed(original: &str, until: i64) -> String {
    with_line(original, &format!("😴 Snoozed until <t:{until}:f>"))
}

/// The "I'll remind you" reply after its Cancel button was pressed.
pub fn cancelled(original: &str) -> String {
    with_line(original, "❌ Cancelled")
}

/// The delivered reminder's text after `[Cancel snooze]` was pressed.
pub fn snooze_cancelled(original: &str) -> String {
    with_line(original, "❌ Snooze cancelled")
}

/// The delivered recurring reminder's text after `🛑 Stop repeating` was pressed.
pub fn stopped_repeating(original: &str) -> String {
    with_line(original, "🛑 Stopped repeating")
}

/// `original` with a small line under it. Discord allows 2000 characters, so the original is
/// cut to leave room for the line.
fn with_line(original: &str, line: &str) -> String {
    let line = format!("\n-# {line}");
    let room = 2000 - line.chars().count();
    format!("{}{line}", shorten(original, room))
}

/// 2-field modal (`When` + `Message`) for creating a new reminder from `/dashboard`.
pub fn create_modal() -> Modal {
    let mut modal = Modal::new(Action::CreateModal.custom_id(), "New Reminder").input(
        "When",
        TextBox::short("when")
            .placeholder("in 2h, tomorrow at 9am, every monday at 9:00")
            .max_length(100)
            .required(true),
    );
    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let message_input = TextInput {
        id: None,
        custom_id: "message".to_string(),
        label: None,
        max_length: Some(MAX_REMINDER_MESSAGE_CHARS as u16),
        min_length: Some(1),
        placeholder: Some("What should I remind you about?".to_string()),
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: None,
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Message".to_string(),
        description: None,
        component: Box::new(Component::TextInput(message_input)),
    }));
    modal
}

/// Formats where a reminder will be delivered (`<#channel>` or `DM`).
pub fn destination_label(summary: &Summary) -> String {
    match summary.guild_id {
        Some(_) => format!("<#{}>", summary.channel_id),
        None => "DM".to_string(),
    }
}

/// Paginated Components V2 list view for `/reminders` (10 reminders per page + Select Menu).
pub fn list_draft(
    reminders: &[Summary],
    page: usize,
    note: Option<&str>,
    zone: Tz,
    tz_unset: bool,
) -> Draft {
    let mut text = note.map(|n| format!("{n}\n\n")).unwrap_or_default();
    if reminders.is_empty() {
        text.push_str("### ⏰ Your reminders\nYou have no pending reminders.");
        if tz_unset {
            text.push('\n');
            text.push_str(UTC_HINT);
        }
        let mut row = vec![
            button(
                Action::NewModal.custom_id(),
                "New Reminder",
                ButtonStyle::Primary,
            )
            .emoji(emoji("➕")),
            button(
                Action::Page { page: 0 }.custom_id(),
                "Refresh",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🔄")),
            dashboard_back_button(),
        ];
        if tz_unset {
            row.push(dashboard_tz_button());
        }
        return Draft::new()
            .v2()
            .ephemeral()
            .components(vec![v2_container(
                Some(ACCENT_ACTIVE),
                vec![
                    v2_text(shorten(&text, MAX_V2_TEXT)),
                    v2_separator(),
                    buttons(row),
                ],
            )])
            .allowed_mentions(no_pings());
    }

    let total = reminders.len();
    let total_pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PAGE_SIZE;
    let slice = &reminders[start..(start + PAGE_SIZE).min(total)];

    if total_pages > 1 {
        text.push_str(&format!(
            "### ⏰ Your reminders — Page {}/{total_pages} ({total} total)\n",
            page + 1
        ));
    } else {
        text.push_str(&format!("### ⏰ Your reminders ({total})\n"));
    }

    for (idx, reminder) in slice.iter().enumerate() {
        let num = start + idx + 1;
        let images = match reminder.image_count {
            0 => String::new(),
            1 => " (1 image)".to_string(),
            n => format!(" ({n} images)"),
        };
        let repeat = match &reminder.repeat {
            Some(repeat) => format!(" 🔁 {}", parse::repeat_for_display(repeat, zone)),
            None => String::new(),
        };
        let where_str = destination_label(reminder);
        text.push_str(&format!(
            "{num}. <t:{}:R> (<t:{}:f>) · {where_str}{repeat}: {}{images}\n",
            reminder.fire_at,
            reminder.fire_at,
            shorten(&one_line(&reminder.message), 60)
        ));
    }

    if tz_unset {
        text.push_str(UTC_HINT);
    }

    let options = slice.iter().enumerate().map(|(idx, reminder)| {
        let num = start + idx + 1;
        let label = shorten(&format!("{num}. {}", one_line(&reminder.message)), 100);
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
        let opt =
            menu_option(label, reminder.id.to_string()).description(shorten(&description, 100));
        if reminder.repeat.is_some() {
            opt.emoji(emoji("🔁"))
        } else {
            opt.emoji(emoji("⏰"))
        }
    });

    let select = menu(Action::Select { page }.custom_id(), options)
        .placeholder("Select a reminder to inspect or manage…");

    let mut children = vec![
        v2_text(shorten(&text, MAX_V2_TEXT)),
        v2_separator(),
        menu_row(select),
    ];

    if total_pages > 1 {
        children.push(buttons([
            button(
                Action::Page {
                    page: page.saturating_sub(1),
                }
                .custom_id(),
                "◀ Prev",
                ButtonStyle::Secondary,
            )
            .disabled(page == 0),
            button(
                format!("reminders:noop:{page}"),
                format!("Page {} / {total_pages}", page + 1),
                ButtonStyle::Secondary,
            )
            .disabled(true),
            button(
                Action::Page {
                    page: (page + 1).min(total_pages - 1),
                }
                .custom_id(),
                "Next ▶",
                ButtonStyle::Secondary,
            )
            .disabled(page + 1 >= total_pages),
        ]));
    }
    let mut actions = vec![
        button(
            Action::NewModal.custom_id(),
            "New Reminder",
            ButtonStyle::Primary,
        )
        .emoji(emoji("➕")),
        button(
            Action::Page { page }.custom_id(),
            "Refresh",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
        dashboard_back_button(),
    ];
    if tz_unset {
        actions.push(dashboard_tz_button());
    }
    children.push(buttons(actions));

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT_ACTIVE), children)])
        .allowed_mentions(no_pings())
}

/// Components V2 detail view for a single pending reminder: full text, `<t:fire_at:f>`,
/// destination channel/DM, repeat rule, image count, and management buttons.
pub fn detail_draft(
    summary: &Summary,
    page: usize,
    note: Option<&str>,
    zone: Tz,
    tz_unset: bool,
    confirm_delete: bool,
) -> Draft {
    let accent = if confirm_delete {
        ACCENT_DANGER
    } else {
        ACCENT_ACTIVE
    };
    let mut text = note.map(|n| format!("{n}\n\n")).unwrap_or_default();
    text.push_str("### ⏰ Reminder details\n");
    text.push_str(&format!(
        "**When:** <t:{}:f> (<t:{}:R>)\n**Where:** {}\n",
        summary.fire_at,
        summary.fire_at,
        destination_label(summary)
    ));
    let repeat_label = match &summary.repeat {
        Some(repeat) => format!("🔁 {}", parse::repeat_for_display(repeat, zone)),
        None => "One-off".to_string(),
    };
    text.push_str(&format!("**Repeat:** {repeat_label}\n"));
    if summary.image_count > 0 {
        text.push_str(&format!(
            "**Attachments:** {}\n",
            count(summary.image_count, "image")
        ));
    }
    text.push_str("\n**Message**\n");
    text.push_str(&shorten(&summary.message, MAX_REMINDER_MESSAGE_CHARS));
    if tz_unset {
        text.push('\n');
        text.push_str(UTC_HINT);
    }

    let id = summary.id;
    let mut children = vec![v2_text(shorten(&text, MAX_V2_TEXT)), v2_separator()];

    if confirm_delete {
        children.push(v2_text(
            "⚠️ **Delete this reminder?** This cannot be undone.",
        ));
        children.push(buttons([
            button(
                Action::DetailDeleteConfirm { id, page }.custom_id(),
                "⚠️ Confirm Delete",
                ButtonStyle::Danger,
            ),
            button(
                Action::Detail { id, page }.custom_id(),
                "Keep",
                ButtonStyle::Secondary,
            ),
        ]));
    } else {
        children.push(buttons([
            button(
                Action::DetailEdit { id, page }.custom_id(),
                "✏️ Edit",
                ButtonStyle::Primary,
            ),
            button(
                Action::DetailDelay { id, page }.custom_id(),
                "⏰ +1h",
                ButtonStyle::Secondary,
            ),
            button(
                Action::DetailDeleteAsk { id, page }.custom_id(),
                "🗑 Delete",
                ButtonStyle::Danger,
            ),
            button(
                Action::Page { page }.custom_id(),
                "← Back",
                ButtonStyle::Secondary,
            ),
        ]));
    }

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(accent), children)])
        .allowed_mentions(no_pings())
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::reminders::store::Image;
    use chrono::TimeZone;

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
        let text = content(&fired_message(&reminder(), 1000, true, Tz::UTC, None));
        assert_eq!(
            text,
            "<@2> ⏰ check the oven\n-# [Reminder set](<https://discord.com/channels/4/3/5>) <t:500:f>"
        );

        let mut dm = reminder();
        dm.guild_id = None;
        assert!(
            content(&fired_message(&dm, 1000, true, Tz::UTC, None)).contains("/channels/@me/3/5")
        );

        let mut imported = reminder();
        imported.source_message_id = None;
        assert!(
            content(&fired_message(&imported, 1000, true, Tz::UTC, None))
                .contains("-# Reminder set <t:500:f>")
        );
    }

    #[test]
    fn fired_message_counts_missing_images() {
        let mut r = reminder();
        assert!(!content(&fired_message(&r, 1000, true, Tz::UTC, None)).contains("missing"));
        assert!(
            content(&fired_message(&r, 1000, false, Tz::UTC, None)).ends_with(" · [image missing]")
        );
        r.missing_images = 2;
        assert!(
            content(&fired_message(&r, 1000, true, Tz::UTC, None))
                .ends_with(" · [2 images missing]")
        );
        assert!(
            content(&fired_message(&r, 1000, false, Tz::UTC, None))
                .ends_with(" · [3 images missing]")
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
    fn recurring_fired_message_includes_next_timestamp_and_stop_button() {
        let mut r = reminder();
        r.repeat = Some("every monday at 9:00 UTC".into());
        let draft = fired_message(&r, 1000, true, Tz::UTC, Some(605_800));
        let json = serde_json::to_value(&draft).unwrap();
        let text = json["content"].as_str().unwrap();
        assert!(
            text.ends_with(" · 🔁 every monday at 9:00 · next <t:605800:R>"),
            "{text}"
        );
        let labels: Vec<&str> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            ["10 min", "1 hour", "Pick a time…", "🛑 Stop repeating"]
        );
    }

    #[test]
    fn snooze_buttons_without_repeat() {
        let json =
            serde_json::to_value(fired_message(&reminder(), 1000, true, Tz::UTC, None)).unwrap();
        let labels: Vec<&str> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["10 min", "1 hour", "Pick a time…"]);
    }

    #[test]
    fn list_draft_paginates_v2_with_10_per_page_and_utc_hint() {
        let reminders: Vec<Summary> = (1..=12)
            .map(|id| Summary {
                id,
                channel_id: 99,
                guild_id: Some(10),
                message: format!("Reminder #{id}"),
                fire_at: 1_800_000_000 + id * 60,
                image_count: usize::from(id == 1),
                repeat: (id == 2).then(|| "every monday at 9:00 UTC".into()),
            })
            .collect();
        let draft = list_draft(&reminders, 0, Some("🗑️ Reminder deleted."), Tz::UTC, true);
        let json = serde_json::to_value(&draft).unwrap();
        assert!(json.get("content").is_none());
        let children = json["components"][0]["components"].as_array().unwrap();
        let body = children[0]["content"].as_str().unwrap();
        assert!(body.contains("Page 1/2 (12 total)"));
        assert!(body.contains("<#99>"));
        assert!(body.contains(UTC_HINT));

        let opts = children[2]["components"][0]["options"].as_array().unwrap();
        assert_eq!(opts.len(), 10);
        assert_eq!(opts[0]["value"], "1");
        assert_eq!(opts[9]["value"], "10");

        let nav = children[3]["components"].as_array().unwrap();
        assert_eq!(nav[0]["disabled"].as_bool(), Some(true));
        assert_ne!(nav[2]["disabled"].as_bool(), Some(true));
    }

    #[test]
    fn detail_draft_renders_buttons_and_confirm_delete() {
        let summary = Summary {
            id: 7,
            channel_id: 55,
            guild_id: None,
            message: "Buy groceries and water plants".into(),
            fire_at: 1_800_000_000,
            image_count: 2,
            repeat: Some("every day at 9:00 UTC".into()),
        };
        let draft = detail_draft(&summary, 1, None, Tz::UTC, false, false);
        let json = serde_json::to_value(&draft).unwrap();
        let children = json["components"][0]["components"].as_array().unwrap();
        let body = children[0]["content"].as_str().unwrap();
        assert!(body.contains("Buy groceries and water plants"));
        assert!(body.contains("**Where:** DM"));
        assert!(body.contains("<t:1800000000:f>"));
        assert!(body.contains("2 images"));
        let labels: Vec<&str> = children[2]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["✏️ Edit", "⏰ +1h", "🗑 Delete", "← Back"]);

        let confirm = detail_draft(&summary, 1, None, Tz::UTC, false, true);
        let cjson = serde_json::to_value(&confirm).unwrap();
        let cchildren = cjson["components"][0]["components"].as_array().unwrap();
        let clabels: Vec<&str> = cchildren[3]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(clabels, ["⚠️ Confirm Delete", "Keep"]);
    }

    #[test]
    fn timezone_formatting_and_v2_card_have_15_zones() {
        let now = Utc.with_ymd_and_hms(2026, 7, 15, 19, 15, 0).unwrap();
        assert_eq!(
            format_zone_label("Europe/Oslo", Tz::Europe__Oslo, now),
            "Europe/Oslo — 21:15 (CEST)"
        );
        let unset = timezone_dashboard_draft(None, now, None, true);
        let ujson = serde_json::to_value(&unset).unwrap();
        let uchildren = ujson["components"][0]["components"].as_array().unwrap();
        assert!(
            uchildren[0]["content"]
                .as_str()
                .unwrap()
                .contains("Not set yet")
        );
        let opts = uchildren[2]["components"][0]["options"].as_array().unwrap();
        assert_eq!(opts.len(), 15);
        assert!(
            opts.iter()
                .any(|o| o["label"].as_str() == Some("Europe/Oslo — 21:15 (CEST)"))
        );
        let btns = uchildren[3]["components"].as_array().unwrap();
        assert_eq!(btns.len(), 2);
        assert_eq!(btns[0]["custom_id"], "reminders:tzmodal");
        assert_eq!(btns[1]["custom_id"], "dashboard:home");

        let set = timezone_dashboard_draft(Some(Tz::Europe__Oslo), now, Some("✅ Saved."), false);
        let sjson = serde_json::to_value(&set).unwrap();
        let schildren = sjson["components"][0]["components"].as_array().unwrap();
        let body = schildren[0]["content"].as_str().unwrap();
        assert!(body.contains("✅ Saved."));
        assert!(body.contains("Europe/Oslo"));
        let sopts = schildren[2]["components"][0]["options"].as_array().unwrap();
        assert!(
            sopts
                .iter()
                .any(|o| o["value"] == "Europe/Oslo" && o["default"] == true)
        );
        let sbtns = schildren[3]["components"].as_array().unwrap();
        assert_eq!(sbtns.len(), 1);
        assert_eq!(sbtns[0]["custom_id"], "reminders:tzmodal");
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
            Action::CancelSnooze { id: 12 },
            Action::StopRepeat {
                id: 12,
                next: 1_800_000_000,
            },
            Action::PickTimezone,
            Action::PickDashboardTimezone,
            Action::OpenTimezoneModal,
            Action::SetTimezoneModal,
            Action::Page { page: 2 },
            Action::Select { page: 1 },
            Action::Detail { id: 12, page: 1 },
            Action::DetailEdit { id: 12, page: 1 },
            Action::EditModal { id: 12, page: 1 },
            Action::DetailDelay { id: 12, page: 1 },
            Action::DetailDeleteAsk { id: 12, page: 1 },
            Action::DetailDeleteConfirm { id: 12, page: 1 },
        ] {
            let id = action.custom_id();
            let rest = id.strip_prefix("reminders:").unwrap();
            assert_eq!(Action::parse(rest), Some(action));
        }
        assert_eq!(Action::parse("snooze:x:10"), None);
        assert_eq!(Action::parse("explode"), None);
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
        let text = content(&fired_message(
            &r,
            r.fire_at + 600,
            false,
            Tz::UTC,
            Some(1_800_605_800),
        ));
        assert!(
            text.chars().count() <= MAX_MESSAGE_CHARS,
            "got {} chars",
            text.chars().count()
        );
        assert!(text.contains(", due <t:1800001000:R>"), "{text}");
        assert!(text.contains(" · 🔁 "), "{text}");
        assert!(text.contains(" · next <t:1800605800:R>"), "{text}");
        assert!(text.ends_with(" · [4 images missing]"), "{text}");
    }
}
