//! What routines look like in Discord: plain notification messages, `/routines` list,
//! interactive buttons, and custom IDs.

use chrono_tz::Tz;
use twilight_model::channel::message::component::{ButtonStyle, Component};

use super::store::RoutineTask;
use super::watch;
use crate::util::discord::{Draft, UserId, button, buttons, no_pings, ping_users};
use crate::util::schedule;
use crate::util::shorten;
use crate::util::split::{DISCORD_LIMIT, split_message};

/// Discord allows at most 5 action rows per message.
const MAX_BUTTON_ROWS: usize = 5;
/// Room reserved in the last chunk of a delivered routine message for the footer line.
const FOOTER_ROOM: usize = 180;
/// Maximum characters for the optional status note at the top of `/routines`.
const MAX_NOTE_CHARS: usize = 350;

/// Every button this feature makes. Custom IDs are built and parsed only here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Pause { id: i64 },
    Resume { id: i64 },
    Cancel { id: i64 },
    Run { id: i64 },
}

impl Action {
    pub fn custom_id(self) -> String {
        match self {
            Action::Pause { id } => format!("routines:pause:{id}"),
            Action::Resume { id } => format!("routines:resume:{id}"),
            Action::Cancel { id } => format!("routines:cancel:{id}"),
            Action::Run { id } => format!("routines:run:{id}"),
        }
    }

    /// Parses what the dispatcher passes on: the ID without the `routines:` prefix.
    pub fn parse(action: &str) -> Option<Action> {
        let parts: Vec<&str> = action.split(':').collect();
        match parts.as_slice() {
            ["pause", id] => Some(Action::Pause {
                id: id.parse().ok()?,
            }),
            ["resume", id] => Some(Action::Resume {
                id: id.parse().ok()?,
            }),
            ["cancel", id] => Some(Action::Cancel {
                id: id.parse().ok()?,
            }),
            ["run", id] => Some(Action::Run {
                id: id.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// The `/routines` list, with interactive Pause/Resume, Run, and Cancel buttons for up to 5
/// routines (Discord's 5-row limit).
pub fn list_message(
    tasks: &[RoutineTask],
    note: Option<&str>,
    zone: Tz,
    show_owners: bool,
) -> (String, Vec<Component>) {
    let mut text = note
        .map(|n| format!("{}\n", shorten(n, MAX_NOTE_CHARS)))
        .unwrap_or_default();
    if tasks.is_empty() {
        if show_owners {
            text.push_str("There are no scheduled routines in this server.");
        } else {
            text.push_str("You have no scheduled routines here. Ask Vivy in chat to schedule one!");
        }
        return (text, Vec::new());
    }

    let heading = if show_owners {
        "**Server routines**\n"
    } else {
        "**Your routines**\n"
    };
    text.push_str(heading);

    let total = tasks.len();
    let max_listed = total.min(15);
    let mut shown_count = 0;

    for task in &tasks[..max_listed] {
        let status = if task.paused { "⏸️" } else { "▶️" };
        let schedule_part = match &task.repeat_rule {
            Some(rule) => format!("🔁 {}", schedule::repeat_for_display(rule, zone)),
            None => "one-off".to_string(),
        };
        let timing = if task.paused {
            "paused".to_string()
        } else {
            format!("next <t:{}:R>", task.next_run_at)
        };
        let mut extras = Vec::new();
        if let Some(url) = task.watch_url.as_deref() {
            extras.push(format!("👁️ {}", watch::display_host(url)));
        } else if task.only_if_triggered {
            extras.push("quiet".to_string());
        }
        if let Some(max) = task.max_runs {
            extras.push(format!("{}/{max} runs", task.run_count));
        } else if task.run_count > 0 {
            extras.push(format!("{} runs", task.run_count));
        }
        if task.consecutive_failures > 0 {
            extras.push(format!("{} fails", task.consecutive_failures));
        }
        let extra_str = if extras.is_empty() {
            String::new()
        } else {
            format!(" · {}", extras.join(", "))
        };
        let owner_str = if show_owners {
            format!(" · <@{}>", task.user_id)
        } else {
            String::new()
        };
        let line = format!(
            "{status} **#{}** ({schedule_part}, {timing}{extra_str}{owner_str}): {}\n",
            task.id,
            shorten(&one_line(&task.prompt), 80),
        );

        let footer_reserve = 95;
        if shown_count > 0
            && text.chars().count() + line.chars().count() + footer_reserve > DISCORD_LIMIT
        {
            break;
        }
        text.push_str(&line);
        shown_count += 1;
    }

    if shown_count < total {
        text.push_str(&format!("-# Showing {shown_count} of {total} routines."));
        if shown_count > MAX_BUTTON_ROWS {
            text.push_str(" Buttons shown for the first 5.");
        }
    } else if shown_count > MAX_BUTTON_ROWS {
        text.push_str("-# Buttons shown for the first 5 routines.");
    }

    if text.chars().count() > DISCORD_LIMIT {
        text = shorten(&text, DISCORD_LIMIT);
    }

    let rows: Vec<Component> = tasks
        .iter()
        .take(shown_count.min(MAX_BUTTON_ROWS))
        .map(task_button_row)
        .collect();
    (text, rows)
}

/// One compact row of buttons for a routine in `/routines`: Pause/Resume, Run, Cancel.
fn task_button_row(task: &RoutineTask) -> Component {
    let id = task.id;
    let toggle = if task.paused {
        button(
            Action::Resume { id }.custom_id(),
            format!("▶ Resume #{id}"),
            ButtonStyle::Success,
        )
    } else {
        button(
            Action::Pause { id }.custom_id(),
            format!("⏸ Pause #{id}"),
            ButtonStyle::Secondary,
        )
    };
    let run = button(
        Action::Run { id }.custom_id(),
        format!("⚡ Run #{id}"),
        ButtonStyle::Primary,
    );
    let cancel = button(
        Action::Cancel { id }.custom_id(),
        format!("🗑 Cancel #{id}"),
        ButtonStyle::Danger,
    );
    buttons(vec![toggle, run, cancel])
}

/// Compact buttons attached to a delivered routine notification so the user can stop a
/// noisy watcher in one click.
pub fn notification_buttons(id: i64) -> Component {
    buttons(vec![
        button(
            Action::Pause { id }.custom_id(),
            "⏸ Pause",
            ButtonStyle::Secondary,
        ),
        button(
            Action::Cancel { id }.custom_id(),
            "🗑 Cancel",
            ButtonStyle::Danger,
        ),
    ])
}

/// Plain Discord message(s) for a routine's output: pings the owner on the first message,
/// splits cleanly at 2,000 characters, adds a compact footer, and attaches `[⏸ Pause, 🗑 Cancel]`
/// on the last message when `still_scheduled` is true.
pub fn fired_messages(
    task: &RoutineTask,
    body: &str,
    zone: Tz,
    still_scheduled: bool,
) -> Vec<Draft> {
    let body = body.trim();
    let ping = format!("<@{}>", task.user_id);
    let combined = if body.is_empty() {
        format!("{ping} (routine #{} ran with no output)", task.id)
    } else {
        format!("{ping} {body}")
    };

    let footer = notification_footer(task, zone, still_scheduled);
    let mut parts = split_message(&combined, DISCORD_LIMIT);
    if let Some(last) = parts.pop() {
        parts.extend(split_message(&last, DISCORD_LIMIT - FOOTER_ROOM));
    }
    if parts.is_empty() {
        parts.push(ping);
    }

    if let Some(last) = parts.last_mut() {
        let room = DISCORD_LIMIT.saturating_sub(footer.chars().count() + 1);
        if last.chars().count() > room {
            *last = shorten(last, room);
        }
        last.push('\n');
        last.push_str(&footer);
    }

    let total = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let mut draft = Draft::new().content(part);
            if i == 0 {
                draft = draft.allowed_mentions(ping_users([UserId::new(task.user_id)]));
            } else {
                draft = draft.allowed_mentions(no_pings());
            }
            if i + 1 == total && still_scheduled {
                draft = draft.components(vec![notification_buttons(task.id)]);
            }
            draft
        })
        .collect()
}

fn notification_footer(task: &RoutineTask, zone: Tz, still_scheduled: bool) -> String {
    let mut footer = format!("-# Routine #{}", task.id);
    if let Some(rule) = &task.repeat_rule {
        footer.push_str(&format!(
            " · 🔁 {}",
            schedule::repeat_for_display(rule, zone)
        ));
    }
    let next_count = task.run_count.saturating_add(1);
    if let Some(max) = task.max_runs {
        footer.push_str(&format!(" · run {next_count}/{max}"));
    }
    if !still_scheduled {
        footer.push_str(" · finished");
    }
    shorten(&footer, FOOTER_ROOM.saturating_sub(2))
}

/// Appends a small status line (`-# ...`) under a message, trimming the original if needed
/// to stay within Discord's 2,000-character limit.
pub fn with_status_line(original: &str, line: &str) -> String {
    let line = format!("\n-# {line}");
    let room = DISCORD_LIMIT.saturating_sub(line.chars().count());
    format!("{}{line}", shorten(original, room))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(id: i64) -> RoutineTask {
        RoutineTask {
            id,
            guild_id: Some(10),
            channel_id: 20,
            user_id: 42,
            prompt: "Check for new Rust releases".into(),
            only_if_triggered: true,
            schedule_text: "every day at 9:00".into(),
            repeat_rule: Some("every day at 9:00 UTC".into()),
            tz: "UTC".into(),
            next_run_at: 1_800_000_000,
            last_run_at: None,
            last_summary: None,
            run_count: 1,
            max_runs: Some(10),
            paused: false,
            created_at: 1_700_000_000,
            consecutive_failures: 0,
            watch_url: None,
            watch_etag: None,
            watch_last_modified: None,
            watch_hash: None,
            watch_snippet: None,
        }
    }

    #[test]
    fn action_round_trip() {
        for action in [
            Action::Pause { id: 7 },
            Action::Resume { id: 7 },
            Action::Cancel { id: 7 },
            Action::Run { id: 7 },
        ] {
            let custom = action.custom_id();
            let rest = custom.strip_prefix("routines:").unwrap();
            assert_eq!(Action::parse(rest), Some(action));
        }
        assert_eq!(Action::parse("pause:abc"), None);
        assert_eq!(Action::parse("unknown:1"), None);
    }

    #[test]
    fn fired_messages_include_ping_footer_and_buttons() {
        let task = sample_task(3);
        let drafts = fired_messages(&task, "Rust 1.90 is out!", Tz::UTC, true);
        assert_eq!(drafts.len(), 1);
        let json = serde_json::to_value(&drafts[0]).unwrap();
        let content = json["content"].as_str().unwrap();
        assert!(content.starts_with("<@42> Rust 1.90 is out!"), "{content}");
        assert!(
            content.contains("-# Routine #3 · 🔁 every day at 9:00 · run 2/10"),
            "{content}"
        );
        let labels: Vec<&str> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["⏸ Pause", "🗑 Cancel"]);

        // Finished one-off has no components row.
        let finished = fired_messages(&task, "Done.", Tz::UTC, false);
        let json = serde_json::to_value(&finished[0]).unwrap();
        assert!(json.get("components").is_none());
        assert!(json["content"].as_str().unwrap().contains("finished"));
    }

    #[test]
    fn list_message_respects_discord_limits() {
        let tasks: Vec<RoutineTask> = (1..=8).map(sample_task).collect();
        let (text, rows) = list_message(&tasks, Some("⏸ Paused #1."), Tz::UTC, true);
        assert!(text.chars().count() <= DISCORD_LIMIT);
        assert_eq!(rows.len(), MAX_BUTTON_ROWS);
        assert!(text.contains("**Server routines**"));
        assert!(text.contains("<@42>"));
        assert!(text.contains("Buttons shown for the first 5"));
    }

    #[test]
    fn list_message_truncates_huge_error_note_within_discord_limit() {
        let huge_note = format!("⚠️ Routine #1 failed: {}", "upstream error ".repeat(400));
        let (empty_text, _) = list_message(&[], Some(&huge_note), Tz::UTC, false);
        assert!(empty_text.chars().count() <= DISCORD_LIMIT);
        assert!(empty_text.chars().count() <= MAX_NOTE_CHARS + 100);

        let tasks: Vec<RoutineTask> = (1..=15).map(sample_task).collect();
        let (text, rows) = list_message(&tasks, Some(&huge_note), Tz::UTC, true);
        assert!(
            text.chars().count() <= DISCORD_LIMIT,
            "list exceeded limit: {}",
            text.chars().count()
        );
        assert_eq!(rows.len(), MAX_BUTTON_ROWS);
    }
}
