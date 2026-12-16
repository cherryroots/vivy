//! What routines look like in Discord: plain notification messages, paginated Components V2
//! `/routines` manager (list + detail view + edit modal), buttons, and custom IDs.

use std::collections::HashSet;
use std::time::Duration;

use chrono::DateTime;
use chrono_tz::Tz;
use twilight_model::channel::message::component::{
    ButtonStyle, Component, Label, TextInput, TextInputStyle,
};

use super::scheduler::MAX_CONSECUTIVE_FAILURES;
use super::store::{RoutineRun, RoutineTask};
use super::watch;
use crate::ai::Activity;
use crate::util::discord::{
    Draft, Modal, TextBox, UserId, button, buttons, dashboard_back_button, dashboard_tz_button,
    emoji, menu, menu_option, menu_row, no_pings, ping_users, v2_container, v2_separator, v2_text,
};
use crate::util::schedule;
use crate::util::shorten;
use crate::util::split::{DISCORD_LIMIT, split_message};

/// Number of routines displayed per page in the `/routines` V2 manager.
pub const PAGE_SIZE: usize = 8;
/// Room reserved in the last chunk of a delivered routine message for the footer line.
const FOOTER_ROOM: usize = 220;
/// Maximum characters for the optional status note at the top of `/routines`.
const MAX_NOTE_CHARS: usize = 350;
/// Safe ceiling for a Components V2 TextDisplay block (Discord allows 4,000 across the message).
const MAX_V2_TEXT: usize = 3850;
/// Accent colors for Components V2 containers (unified on `VIVY_TEAL`).
const ACCENT_ACTIVE: u32 = crate::util::discord::VIVY_TEAL;
const ACCENT_PAUSED: u32 = 0x6B7280;
const ACCENT_DANGER: u32 = 0xED4245;

/// Muted hint shown when the user has not configured a timezone yet.
pub const UTC_HINT: &str =
    "-# Showing UTC — click 🌍 Set Timezone below (or run /timezone) to set your local time.";

/// Every button/menu this feature makes. Custom IDs are built and parsed only here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    // Channel notification & backward-compatible actions
    Pause { id: i64 },
    Resume { id: i64 },
    Cancel { id: i64 },
    CancelConfirm { id: i64 },
    CancelKeep { id: i64 },
    Run { id: i64 },
    // Ephemeral V2 manager actions
    NewModal,
    Page { page: usize },
    Select { page: usize },
    Detail { id: i64, page: usize },
    DetailPause { id: i64, page: usize },
    DetailResume { id: i64, page: usize },
    DetailRun { id: i64, page: usize },
    DetailEdit { id: i64, page: usize },
    DetailPrompt { id: i64, page: usize },
    DetailCancelAsk { id: i64, page: usize },
    DetailCancelConfirm { id: i64, page: usize },
}

impl Action {
    pub fn custom_id(self) -> String {
        match self {
            Action::Pause { id } => format!("routines:pause:{id}"),
            Action::Resume { id } => format!("routines:resume:{id}"),
            Action::Cancel { id } => format!("routines:cancel:{id}"),
            Action::CancelConfirm { id } => format!("routines:cancel_yes:{id}"),
            Action::CancelKeep { id } => format!("routines:cancel_no:{id}"),
            Action::Run { id } => format!("routines:run:{id}"),
            Action::NewModal => "routines:newmodal".to_string(),
            Action::Page { page } => format!("routines:page:{page}"),
            Action::Select { page } => format!("routines:select:{page}"),
            Action::Detail { id, page } => format!("routines:detail:{id}:{page}"),
            Action::DetailPause { id, page } => format!("routines:dpause:{id}:{page}"),
            Action::DetailResume { id, page } => format!("routines:dresume:{id}:{page}"),
            Action::DetailRun { id, page } => format!("routines:drun:{id}:{page}"),
            Action::DetailEdit { id, page } => format!("routines:dedit:{id}:{page}"),
            Action::DetailPrompt { id, page } => format!("routines:dprompt:{id}:{page}"),
            Action::DetailCancelAsk { id, page } => format!("routines:dcancel_ask:{id}:{page}"),
            Action::DetailCancelConfirm { id, page } => format!("routines:dcancel_yes:{id}:{page}"),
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
            ["cancel_yes", id] => Some(Action::CancelConfirm {
                id: id.parse().ok()?,
            }),
            ["cancel_no", id] => Some(Action::CancelKeep {
                id: id.parse().ok()?,
            }),
            ["run", id] => Some(Action::Run {
                id: id.parse().ok()?,
            }),
            ["newmodal"] => Some(Action::NewModal),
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
            ["dpause", id, page] => Some(Action::DetailPause {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["dresume", id, page] => Some(Action::DetailResume {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["drun", id, page] => Some(Action::DetailRun {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["dedit", id, page] => Some(Action::DetailEdit {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["dprompt", id, page] => Some(Action::DetailPrompt {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["dcancel_ask", id, page] => Some(Action::DetailCancelAsk {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            ["dcancel_yes", id, page] => Some(Action::DetailCancelConfirm {
                id: id.parse().ok()?,
                page: page.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// Parses a routines modal custom ID (`edit:{id}:{page}`) without the `routines:` prefix.
pub fn parse_edit_modal(action: &str) -> Option<(i64, usize)> {
    let parts: Vec<&str> = action.split(':').collect();
    match parts.as_slice() {
        ["edit", id, page] => Some((id.parse().ok()?, page.parse().ok()?)),
        _ => None,
    }
}

/// Editable schedule string pre-filled in the Edit Routine modal.
pub fn editable_when(task: &RoutineTask, zone: Tz) -> String {
    match &task.repeat_rule {
        Some(rule) => schedule::repeat_for_display(rule, zone),
        None => DateTime::from_timestamp(task.next_run_at, 0)
            .map(|t| t.with_timezone(&zone).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| task.schedule_text.clone()),
    }
}

/// Discord modal for creating a new routine directly from `/dashboard`.
pub fn create_modal() -> Modal {
    let mut modal = Modal::new("routines:create", "New Routine").input(
        "When (schedule)",
        TextBox::short("when")
            .placeholder("e.g. every day at 9:00, every 2 hours, in 30m")
            .max_length(200)
            .required(true),
    );
    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let prompt_input = TextInput {
        id: None,
        custom_id: "prompt".to_string(),
        label: None,
        max_length: Some(super::tools::MAX_PROMPT_CHARS as u16),
        min_length: Some(1),
        placeholder: Some("What should Vivy check, research, or do?".to_string()),
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: None,
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Prompt".to_string(),
        description: None,
        component: Box::new(Component::TextInput(prompt_input)),
    }));
    modal
        .input(
            "Watch URL (optional)",
            TextBox::short("watch_url")
                .placeholder("Optional https:// URL for zero-cost change checks")
                .max_length(500)
                .required(false),
        )
        .input(
            "Max runs (optional)",
            TextBox::short("max_runs")
                .placeholder("Optional positive integer (blank for unlimited)")
                .max_length(16)
                .required(false),
        )
        .input(
            "Quiet watcher? (yes / no)",
            TextBox::short("quiet")
                .placeholder("yes = only notify when triggered; no = always notify")
                .value("no")
                .max_length(16)
                .required(false),
        )
}

/// Discord modal for editing an existing routine's schedule, prompt, watch URL, run cap,
/// and quiet watcher mode.
pub fn edit_modal(task: &RoutineTask, page: usize, zone: Tz) -> Modal {
    let when_value = shorten(&editable_when(task, zone), 200);
    let prompt_value = shorten(&task.prompt, super::tools::MAX_PROMPT_CHARS);

    let mut watch_box = TextBox::short("watch_url")
        .placeholder("Optional https:// URL (leave blank to remove)")
        .max_length(500)
        .required(false);
    if let Some(url) = task.watch_url.as_deref() {
        watch_box = watch_box.value(shorten(url, 500));
    }

    let mut max_runs_box = TextBox::short("max_runs")
        .placeholder("Optional positive integer (blank or 0 for unlimited)")
        .max_length(16)
        .required(false);
    if let Some(max) = task.max_runs {
        max_runs_box = max_runs_box.value(max.to_string());
    }

    let quiet_box = TextBox::short("quiet")
        .placeholder("yes = quiet watcher (NO_NOTIFY), no = always notify")
        .value(if task.only_if_triggered { "yes" } else { "no" })
        .max_length(16)
        .required(false);

    let mut modal = Modal::new(
        format!("routines:edit:{}:{page}", task.id),
        format!("Edit Routine #{}", task.id),
    )
    .input(
        "When (schedule)",
        TextBox::short("when")
            .placeholder("e.g. every day at 9:00, every 2 hours, in 30m")
            .value(when_value)
            .max_length(200)
            .required(true),
    );

    #[allow(deprecated, reason = "the label goes on the Label around it instead")]
    let prompt_input = TextInput {
        id: None,
        custom_id: "prompt".to_string(),
        label: None,
        max_length: Some(super::tools::MAX_PROMPT_CHARS as u16),
        min_length: Some(1),
        placeholder: Some("What should Vivy check, research, or do?".to_string()),
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: Some(prompt_value),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Prompt".to_string(),
        description: None,
        component: Box::new(Component::TextInput(prompt_input)),
    }));

    modal
        .input("Watch URL (optional)", watch_box)
        .input("Max runs (optional)", max_runs_box)
        .input("Quiet watcher? (yes / no)", quiet_box)
}

/// Paginated Components V2 list view for `/routines` (8 routines per page + select menu).
pub fn list_draft(
    tasks: &[RoutineTask],
    page: usize,
    note: Option<&str>,
    zone: Tz,
    tz_unset: bool,
    show_owners: bool,
    running: &HashSet<i64>,
) -> Draft {
    let mut text = note
        .map(|n| format!("{}\n\n", shorten(n, MAX_NOTE_CHARS)))
        .unwrap_or_default();

    if tasks.is_empty() {
        let heading = if show_owners {
            "### 🗓️ Server routines\nThere are no scheduled routines in this server."
        } else {
            "### 🗓️ Your routines\nYou have no scheduled routines here. Ask Vivy in chat to schedule one!"
        };
        text.push_str(heading);
        if tz_unset {
            text.push('\n');
            text.push_str(UTC_HINT);
        }
        let mut row = vec![
            button(
                Action::NewModal.custom_id(),
                "New Routine",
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

    let total = tasks.len();
    let total_pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PAGE_SIZE;
    let slice = &tasks[start..(start + PAGE_SIZE).min(total)];

    let title = if show_owners {
        "Server routines"
    } else {
        "Your routines"
    };
    if total_pages > 1 {
        text.push_str(&format!(
            "### 🗓️ {title} — Page {}/{total_pages} ({total} total)\n",
            page + 1
        ));
    } else {
        text.push_str(&format!("### 🗓️ {title} ({total})\n"));
    }

    for task in slice {
        let is_running = running.contains(&task.id);
        let status = status_emoji(task, is_running);
        let schedule_part = schedule_summary(task, zone);
        let timing = timing_summary(task, is_running);
        let extras = extras_summary(task);
        let owner_str = if show_owners {
            format!(" · <@{}>", task.user_id)
        } else {
            String::new()
        };
        text.push_str(&format!(
            "{status} **#{}** ({schedule_part}, {timing}{extras}{owner_str}): {}\n",
            task.id,
            shorten(&one_line(&task.prompt), 80),
        ));
    }

    if tz_unset {
        text.push_str(UTC_HINT);
    }

    let options = slice.iter().map(|task| {
        let is_running = running.contains(&task.id);
        let label = shorten(&format!("#{} · {}", task.id, one_line(&task.prompt)), 100);
        let desc_timing = if is_running {
            "running now".to_string()
        } else if task.paused {
            "paused".to_string()
        } else {
            schedule_summary(task, zone)
        };
        let desc = shorten(
            &format!(
                "{} · {desc_timing}",
                if task.paused { "Paused" } else { "Active" }
            ),
            100,
        );
        menu_option(label, task.id.to_string())
            .emoji(emoji(status_emoji(task, is_running)))
            .description(desc)
    });

    let select = menu(Action::Select { page }.custom_id(), options)
        .placeholder("Select a routine to inspect or manage…");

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
                format!("routines:noop:{page}"),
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
            "New Routine",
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

/// Components V2 detail view for a single routine, showing full prompt, channel, schedule,
/// watch URL, last 3 run records, and management buttons (or 2-step cancel confirmation).
#[allow(clippy::too_many_arguments)]
pub fn detail_draft(
    task: &RoutineTask,
    runs: &[RoutineRun],
    page: usize,
    note: Option<&str>,
    zone: Tz,
    tz_unset: bool,
    show_owner: bool,
    is_running: bool,
    can_edit: bool,
    can_trigger: bool,
    confirm_cancel: bool,
) -> Draft {
    let status = status_emoji(task, is_running);
    let accent = if confirm_cancel {
        ACCENT_DANGER
    } else if task.paused {
        ACCENT_PAUSED
    } else {
        ACCENT_ACTIVE
    };

    let mut text = note
        .map(|n| format!("{}\n\n", shorten(n, MAX_NOTE_CHARS)))
        .unwrap_or_default();

    let owner_tag = if show_owner {
        format!(" · <@{}>", task.user_id)
    } else {
        String::new()
    };
    text.push_str(&format!("### {status} Routine #{}{owner_tag}\n", task.id));

    let schedule_part = schedule_summary(task, zone);
    let timing = if is_running {
        "running now".to_string()
    } else if task.paused {
        format!("paused (was <t:{}:R>)", task.next_run_at)
    } else {
        format!(
            "next <t:{}:R> (<t:{}:f>)",
            task.next_run_at, task.next_run_at
        )
    };
    let mode = if task.only_if_triggered {
        "Quiet watcher (`NO_NOTIFY`)"
    } else {
        "Always notify"
    };
    let runs_stat = match task.max_runs {
        Some(max) => format!("{}/{max}", task.run_count),
        None => task.run_count.to_string(),
    };

    text.push_str(&format!(
        "**Channel:** <#{}>\n**Schedule:** {schedule_part} · {timing}\n**Mode:** {mode} · **Runs:** {runs_stat}",
        task.channel_id
    ));
    if task.consecutive_failures > 0 {
        text.push_str(&format!(
            " · **Consecutive failures:** {}",
            task.consecutive_failures
        ));
    }
    text.push('\n');

    if let Some(url) = task.watch_url.as_deref() {
        text.push_str(&format!("**Watch URL:** <{url}>\n"));
    }

    let mut tail = String::from("\n\n**Recent runs**\n");
    if runs.is_empty() {
        tail.push_str("-# No runs recorded yet.");
    } else {
        for run in runs.iter().take(3) {
            let line = if let Some(err) = run.error.as_deref() {
                format!("❌ <t:{}:R> — {}", run.ran_at, shorten(&one_line(err), 120))
            } else if run.notified {
                let summary = run
                    .summary
                    .as_deref()
                    .map(|s| shorten(&one_line(s), 120))
                    .unwrap_or_else(|| "Posted update".to_string());
                format!("📨 <t:{}:R> — {summary}", run.ran_at)
            } else {
                let summary = run
                    .summary
                    .as_deref()
                    .map(|s| shorten(&one_line(s), 120))
                    .unwrap_or_else(|| "Silent (NO_NOTIFY)".to_string());
                format!("🤫 <t:{}:R> — {summary}", run.ran_at)
            };
            tail.push_str(&line);
            tail.push('\n');
        }
    }

    if tz_unset {
        if !tail.ends_with('\n') {
            tail.push('\n');
        }
        tail.push_str(UTC_HINT);
    }

    text.push_str("\n**Prompt**\n");
    let used = text.chars().count() + tail.chars().count();
    let prompt_budget = MAX_V2_TEXT.saturating_sub(used).max(200);
    let prompt_truncated = task.prompt.chars().count() > prompt_budget;
    text.push_str(&shorten(&task.prompt, prompt_budget));
    text.push_str(&tail);

    let id = task.id;
    let mut children = vec![v2_text(shorten(&text, MAX_V2_TEXT)), v2_separator()];

    if confirm_cancel {
        children.push(v2_text(format!(
            "⚠️ **Cancel routine #{id}?** This permanently deletes the routine."
        )));
        children.push(buttons([
            button(
                Action::DetailCancelConfirm { id, page }.custom_id(),
                "⚠️ Confirm Cancel",
                ButtonStyle::Danger,
            ),
            button(
                Action::Detail { id, page }.custom_id(),
                "Keep",
                ButtonStyle::Secondary,
            ),
        ]));
    } else {
        let toggle = if task.paused {
            button(
                Action::DetailResume { id, page }.custom_id(),
                "▶ Resume",
                ButtonStyle::Success,
            )
            .disabled(is_running)
        } else {
            button(
                Action::DetailPause { id, page }.custom_id(),
                "⏸ Pause",
                ButtonStyle::Secondary,
            )
            .disabled(is_running)
        };
        let mut row = vec![toggle];
        if can_trigger {
            let run_btn = if is_running {
                button(
                    Action::DetailRun { id, page }.custom_id(),
                    "⏳ Running…",
                    ButtonStyle::Primary,
                )
                .disabled(true)
            } else {
                button(
                    Action::DetailRun { id, page }.custom_id(),
                    "⚡ Run",
                    ButtonStyle::Primary,
                )
            };
            row.push(run_btn);
        }
        if can_edit {
            row.push(
                button(
                    Action::DetailEdit { id, page }.custom_id(),
                    "✏️ Edit",
                    ButtonStyle::Secondary,
                )
                .disabled(is_running),
            );
        }
        row.push(
            button(
                Action::DetailCancelAsk { id, page }.custom_id(),
                "🗑️ Cancel",
                ButtonStyle::Danger,
            )
            .disabled(is_running),
        );
        row.push(button(
            Action::Page { page }.custom_id(),
            "← Back",
            ButtonStyle::Secondary,
        ));
        for chunk in row.chunks(5) {
            children.push(buttons(chunk.to_vec()));
        }
        if prompt_truncated {
            children.push(buttons([button(
                Action::DetailPrompt { id, page }.custom_id(),
                "View Full Prompt",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("📄"))]));
        }
    }

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(accent), children)])
        .allowed_mentions(no_pings())
}

/// Ephemeral 2-step confirmation card shown when clicking `Cancel` on a channel notification.
pub fn channel_cancel_confirm_draft(task: &RoutineTask) -> Draft {
    let preview = shorten(&one_line(&task.prompt), 140);
    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(ACCENT_DANGER),
            vec![
                v2_text(format!(
                    "### ⚠️ Cancel Routine #{}?\nThis permanently deletes the routine.\n-# {preview}",
                    task.id
                )),
                v2_separator(),
                buttons([
                    button(
                        Action::CancelConfirm { id: task.id }.custom_id(),
                        "Confirm Cancel",
                        ButtonStyle::Danger,
                    )
                    .emoji(emoji("🗑️")),
                    button(
                        Action::CancelKeep { id: task.id }.custom_id(),
                        "Keep",
                        ButtonStyle::Secondary,
                    ),
                ]),
            ],
        )])
        .allowed_mentions(no_pings())
}

/// Compact buttons attached to an active delivered routine notification.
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

/// Compact buttons shown on a paused delivered routine notification or auto-pause alert.
pub fn paused_notification_buttons(id: i64) -> Component {
    buttons(vec![
        button(
            Action::Resume { id }.custom_id(),
            "▶ Resume",
            ButtonStyle::Success,
        ),
        button(
            Action::Cancel { id }.custom_id(),
            "🗑 Cancel",
            ButtonStyle::Danger,
        ),
    ])
}

/// Concise channel alert posted when a routine is auto-paused after consecutive failures.
pub fn auto_paused_notice(task: &RoutineTask, last_error: &str) -> Draft {
    let summary = shorten(&one_line(last_error), 300);
    let content = format!(
        "⚠️ <@{}> Routine **#{}** was auto-paused after {MAX_CONSECUTIVE_FAILURES} consecutive failures.\n**Last error:** {summary}\n-# Resume it once the issue is resolved, or cancel it below.",
        task.user_id, task.id
    );
    Draft::new()
        .content(shorten(&content, DISCORD_LIMIT))
        .components(vec![paused_notification_buttons(task.id)])
        .allowed_mentions(ping_users([UserId::new(task.user_id)]))
}

/// Plain Discord message(s) for a routine's output: pings the owner on the first message,
/// splits cleanly at 2,000 characters, adds a compact footer with optional next run timestamp
/// and watch host, and attaches `[⏸ Pause, 🗑 Cancel]` on the last message when scheduled again.
pub fn fired_messages(
    task: &RoutineTask,
    body: &str,
    zone: Tz,
    next_run_at: Option<i64>,
) -> Vec<Draft> {
    let body = body.trim();
    let ping = format!("<@{}>", task.user_id);
    let combined = if body.is_empty() {
        format!("{ping} (routine #{} ran with no output)", task.id)
    } else {
        format!("{ping} {body}")
    };

    let footer = notification_footer(task, zone, next_run_at);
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

    let still_scheduled = next_run_at.is_some();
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

fn notification_footer(task: &RoutineTask, zone: Tz, next_run_at: Option<i64>) -> String {
    let mut footer = format!("-# Routine #{}", task.id);
    if let Some(rule) = &task.repeat_rule {
        footer.push_str(&format!(
            " · 🔁 {}",
            schedule::repeat_for_display(rule, zone)
        ));
    }
    if let Some(url) = task.watch_url.as_deref() {
        footer.push_str(&format!(" · 👁️ {}", watch::display_host(url)));
    }
    let next_count = task.run_count.saturating_add(1);
    if let Some(max) = task.max_runs {
        footer.push_str(&format!(" · run {next_count}/{max}"));
    }
    match next_run_at {
        Some(next) => footer.push_str(&format!(" · next <t:{next}:R>")),
        None => footer.push_str(" · finished"),
    }
    shorten(&footer, FOOTER_ROOM.saturating_sub(2))
}

/// Appends (or replaces an existing pause/resume) status line (`-# ...`) under a channel
/// message, trimming the original if needed to stay within Discord's 2,000-character limit.
pub fn with_status_line(original: &str, line: &str) -> String {
    let base = strip_trailing_routine_status(original);
    let line = format!("\n-# {line}");
    let room = DISCORD_LIMIT.saturating_sub(line.chars().count());
    format!("{}{line}", shorten(base, room))
}

fn strip_trailing_routine_status(text: &str) -> &str {
    if let Some((head, tail)) = text.rsplit_once('\n')
        && (tail.starts_with("-# ⏸️ Routine #") || tail.starts_with("-# ▶️ Routine #"))
    {
        return head;
    }
    text
}

/// Live progress header shown at the top of `/routines` while a manual Run is in flight.
pub fn running_note(id: i64, started_unix: i64, status: &str, tool_calls: usize) -> String {
    let steps = if tool_calls > 0 {
        format!(" · step {tool_calls}")
    } else {
        String::new()
    };
    format!("⏳ Running routine **#{id}** (started <t:{started_unix}:R>{steps}) — {status}")
}

/// Human-readable label for a streamed model [`Activity`].
pub fn activity_status(activity: &Activity) -> String {
    match activity {
        Activity::Thinking => "💭 Thinking…".to_string(),
        Activity::SearchingWeb => "🔍 Searching the web…".to_string(),
        Activity::Searching(query) => format!("🔍 Searching for \"{}\"…", shorten(query, 48)),
        Activity::Reading(site) => format!("📄 Reading {}…", shorten(site, 48)),
        Activity::RunningCode => "💻 Running code…".to_string(),
        Activity::Writing => "✍️ Writing response…".to_string(),
    }
}

/// Fallback label when a tool's owning feature doesn't provide a custom `tool_status`.
pub fn plain_tool_status(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    let label: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    };
    format!("🔧 {label}…")
}

/// Compact elapsed time like `0.4s`, `12.3s`, or `1m 14s`.
pub fn format_duration(elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = elapsed.as_secs();
        let mins = total / 60;
        let rem = total % 60;
        format!("{mins}m {rem}s")
    }
}

/// Compact summary of tools/files used during a run, e.g. `" (3 tools, 1 file)"`.
pub fn run_stats_suffix(tool_calls: usize, files: usize) -> String {
    let mut parts = Vec::new();
    if tool_calls > 0 {
        let noun = if tool_calls == 1 { "tool" } else { "tools" };
        parts.push(format!("{tool_calls} {noun}"));
    }
    if files > 0 {
        let noun = if files == 1 { "file" } else { "files" };
        parts.push(format!("{files} {noun}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn status_emoji(task: &RoutineTask, is_running: bool) -> &'static str {
    if is_running {
        "⏳"
    } else if task.paused {
        "⏸️"
    } else {
        "▶️"
    }
}

fn schedule_summary(task: &RoutineTask, zone: Tz) -> String {
    match &task.repeat_rule {
        Some(rule) => format!("🔁 {}", schedule::repeat_for_display(rule, zone)),
        None => "one-off".to_string(),
    }
}

fn timing_summary(task: &RoutineTask, is_running: bool) -> String {
    if is_running {
        "running now".to_string()
    } else if task.paused {
        "paused".to_string()
    } else {
        format!("next <t:{}:R>", task.next_run_at)
    }
}

fn extras_summary(task: &RoutineTask) -> String {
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
    if extras.is_empty() {
        String::new()
    } else {
        format!(" · {}", extras.join(", "))
    }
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
            Action::Page { page: 2 },
            Action::Select { page: 1 },
            Action::Detail { id: 7, page: 1 },
            Action::DetailPause { id: 7, page: 1 },
            Action::DetailResume { id: 7, page: 1 },
            Action::DetailRun { id: 7, page: 1 },
            Action::DetailEdit { id: 7, page: 1 },
            Action::DetailCancelAsk { id: 7, page: 1 },
            Action::DetailCancelConfirm { id: 7, page: 1 },
        ] {
            let custom = action.custom_id();
            let rest = custom.strip_prefix("routines:").unwrap();
            assert_eq!(Action::parse(rest), Some(action));
        }
        assert_eq!(Action::parse("pause:abc"), None);
        assert_eq!(Action::parse("unknown:1"), None);
        assert_eq!(parse_edit_modal("edit:7:2"), Some((7, 2)));
        assert_eq!(parse_edit_modal("edit:abc:2"), None);
    }

    #[test]
    fn fired_messages_include_next_timestamp_watch_host_and_buttons() {
        let mut task = sample_task(3);
        task.watch_url = Some("https://github.com/rust-lang/rust/releases.atom".into());
        let drafts = fired_messages(&task, "Rust 1.90 is out!", Tz::UTC, Some(1_800_086_400));
        assert_eq!(drafts.len(), 1);
        let json = serde_json::to_value(&drafts[0]).unwrap();
        let content = json["content"].as_str().unwrap();
        assert!(content.starts_with("<@42> Rust 1.90 is out!"), "{content}");
        assert!(
            content.contains("-# Routine #3 · 🔁 every day at 9:00 · 👁️ github.com · run 2/10 · next <t:1800086400:R>"),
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
        let finished = fired_messages(&task, "Done.", Tz::UTC, None);
        let json = serde_json::to_value(&finished[0]).unwrap();
        assert!(json.get("components").is_none());
        assert!(json["content"].as_str().unwrap().contains("finished"));
    }

    #[test]
    fn auto_paused_notice_pings_owner_with_resume_and_cancel() {
        let task = sample_task(9);
        let draft = auto_paused_notice(&task, "HTTP 502 Bad Gateway");
        let json = serde_json::to_value(&draft).unwrap();
        let content = json["content"].as_str().unwrap();
        assert!(content.contains("<@42>"));
        assert!(content.contains("#9"));
        assert!(content.contains("5 consecutive failures"));
        assert!(content.contains("HTTP 502 Bad Gateway"));
        let labels: Vec<&str> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["▶ Resume", "🗑 Cancel"]);
    }

    #[test]
    fn list_draft_paginates_v2_and_includes_utc_hint() {
        let tasks: Vec<RoutineTask> = (1..=10).map(sample_task).collect();
        let draft = list_draft(
            &tasks,
            0,
            Some("⏸ Paused #1."),
            Tz::UTC,
            true,
            true,
            &HashSet::new(),
        );
        let json = serde_json::to_value(&draft).unwrap();
        assert!(json.get("content").is_none());
        let container = &json["components"][0];
        let children = container["components"].as_array().unwrap();
        let body = children[0]["content"].as_str().unwrap();
        assert!(body.contains("Server routines — Page 1/2 (10 total)"));
        assert!(body.contains("<@42>"));
        assert!(body.contains(UTC_HINT));

        // Select menu has 8 options on page 0.
        let select_opts = children[2]["components"][0]["options"].as_array().unwrap();
        assert_eq!(select_opts.len(), 8);
        assert_eq!(select_opts[0]["value"].as_str(), Some("1"));
        assert_eq!(select_opts[7]["value"].as_str(), Some("8"));

        // Pagination row has Prev (disabled), Page 1 / 2, Next (enabled).
        let nav = children[3]["components"].as_array().unwrap();
        assert_eq!(nav[0]["disabled"].as_bool(), Some(true));
        assert_ne!(nav[2]["disabled"].as_bool(), Some(true));
    }

    #[test]
    fn detail_draft_renders_runs_actions_and_confirm_cancel() {
        let mut task = sample_task(5);
        task.watch_url = Some("https://example.com/feed.xml".into());
        let runs = vec![
            RoutineRun {
                id: 12,
                task_id: 5,
                scope: "guild:10".into(),
                ran_at: 1_799_999_000,
                notified: true,
                summary: Some("Found release v1.90".into()),
                error: None,
            },
            RoutineRun {
                id: 11,
                task_id: 5,
                scope: "guild:10".into(),
                ran_at: 1_799_990_000,
                notified: false,
                summary: None,
                error: Some("timeout".into()),
            },
        ];

        let draft = detail_draft(
            &task,
            &runs,
            1,
            None,
            Tz::UTC,
            false,
            false,
            false,
            true,
            true,
            false,
        );
        let json = serde_json::to_value(&draft).unwrap();
        let children = json["components"][0]["components"].as_array().unwrap();
        let body = children[0]["content"].as_str().unwrap();
        assert!(body.contains("<#20>"));
        assert!(body.contains("https://example.com/feed.xml"));
        assert!(body.contains("Found release v1.90"));
        assert!(body.contains("timeout"));

        let labels: Vec<&str> = children[2]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            ["⏸ Pause", "⚡ Run", "✏️ Edit", "🗑️ Cancel", "← Back"]
        );

        // When viewer cannot edit or trigger (e.g. admin viewing an owner's routine),
        // omit Edit and Run buttons instead of showing unusable controls.
        let restricted = detail_draft(
            &task,
            &runs,
            1,
            None,
            Tz::UTC,
            false,
            true,
            false,
            false,
            false,
            false,
        );
        let rjson = serde_json::to_value(&restricted).unwrap();
        let rlabels: Vec<&str> = rjson["components"][0]["components"][2]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(rlabels, ["⏸ Pause", "🗑️ Cancel", "← Back"]);

        let confirm = detail_draft(
            &task,
            &runs,
            1,
            None,
            Tz::UTC,
            false,
            false,
            false,
            true,
            true,
            true,
        );
        let cjson = serde_json::to_value(&confirm).unwrap();
        let cchildren = cjson["components"][0]["components"].as_array().unwrap();
        let clabels: Vec<&str> = cchildren[3]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(clabels, ["⚠️ Confirm Cancel", "Keep"]);
    }

    #[test]
    fn edit_modal_prefills_all_five_fields() {
        let mut task = sample_task(4);
        task.watch_url = Some("https://example.com/rss".into());
        let modal = edit_modal(&task, 2, Tz::UTC);
        assert_eq!(modal.custom_id, "routines:edit:4:2");
        assert_eq!(modal.components.len(), 5);
    }

    #[test]
    fn duration_and_stats_formatting() {
        assert_eq!(format_duration(Duration::from_millis(420)), "0.4s");
        assert_eq!(format_duration(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(format_duration(Duration::from_secs(74)), "1m 14s");
        assert_eq!(run_stats_suffix(0, 0), "");
        assert_eq!(run_stats_suffix(1, 0), " (1 tool)");
        assert_eq!(run_stats_suffix(3, 2), " (3 tools, 2 files)");
    }

    #[test]
    fn with_status_line_replaces_previous_toggle_status() {
        let first = with_status_line("Update\n-# Routine #1", "⏸️ Routine #1 paused.");
        let second = with_status_line(&first, "▶️ Routine #1 resumed.");
        assert!(!second.contains("paused"));
        assert!(second.ends_with("-# ▶️ Routine #1 resumed."));
    }
}
