//! Pure Discord Components V2 card renderers and custom ID helpers.
//!
//! Nothing here touches SQLite or Discord HTTP, so every layout and Discord limit
//! invariant can be checked directly in unit tests.

use std::collections::HashSet;

use twilight_model::channel::message::component::{ButtonStyle, Component};

use super::store::{Card, CardKind, CardResponse, CardSummary, CardView};
use crate::util::discord::{
    Draft, GuildId, MessageId, VIVY_TEAL, button, buttons, dashboard_back_button, emoji, menu,
    menu_option, menu_row, message_link, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::shorten;

/// Blurple accent for an open poll card.
pub const ACCENT_POLL: u32 = 0x5865F2;
/// Emerald accent for an open RSVP card.
pub const ACCENT_RSVP: u32 = 0x3BA55C;
/// Amber accent for an open checklist card.
pub const ACCENT_CHECKLIST: u32 = 0xFAA61A;
/// Coral/orange accent for an open counter / scoreboard card.
pub const ACCENT_COUNTER: u32 = 0xF97316;
/// Royal purple accent for an open reveal / paged card.
pub const ACCENT_REVEAL: u32 = 0x9B59B6;
/// Cyan/teal accent for an open teams / lobby card.
pub const ACCENT_TEAMS: u32 = 0x00B8D9;
/// Muted slate-gray accent once a card is closed.
pub const ACCENT_CLOSED: u32 = 0x6E7681;

const BAR_WIDTH: usize = 10;
const MAX_BUTTON_LABEL_CHARS: usize = 40;
const MAX_NAMES_SHOWN: usize = 12;
/// Combined character budget across all Components V2 `TextDisplay` blocks in one card
/// (leaves 100 chars of headroom below Discord's hard 4,000-character limit).
pub const MAX_V2_TEXT_CHARS: usize = 3900;

/// Parsed button action routed from `Cards::on_component`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Option { card_id: i64, idx: usize },
    Increment { card_id: i64, idx: usize },
    Decrement { card_id: i64, idx: usize },
    Reset { card_id: i64 },
    ResetConfirm { card_id: i64 },
    ResetCancel { card_id: i64 },
    PrevPage { card_id: i64 },
    NextPage { card_id: i64 },
    JumpPage { card_id: i64 },
    ToggleReveal { card_id: i64 },
    Peek { card_id: i64 },
    Close { card_id: i64 },
    Reopen { card_id: i64 },
    MyVote { card_id: i64 },
    Voters { card_id: i64 },
    DashPage { page: usize },
    DashSelect { page: usize },
    DashClose { card_id: i64, page: usize },
    DashReopen { card_id: i64, page: usize },
}

impl Action {
    pub fn card_id(self) -> Option<i64> {
        match self {
            Action::Option { card_id, .. }
            | Action::Increment { card_id, .. }
            | Action::Decrement { card_id, .. }
            | Action::Reset { card_id }
            | Action::ResetConfirm { card_id }
            | Action::ResetCancel { card_id }
            | Action::PrevPage { card_id }
            | Action::NextPage { card_id }
            | Action::JumpPage { card_id }
            | Action::ToggleReveal { card_id }
            | Action::Peek { card_id }
            | Action::Close { card_id }
            | Action::Reopen { card_id }
            | Action::MyVote { card_id }
            | Action::Voters { card_id }
            | Action::DashClose { card_id, .. }
            | Action::DashReopen { card_id, .. } => Some(card_id),
            Action::DashPage { .. } | Action::DashSelect { .. } => None,
        }
    }
}

/// Full `custom_id` for an option/RSVP/checklist/team button: `cards:opt:<card_id>:<idx>`.
pub fn option_button_id(card_id: i64, idx: usize) -> String {
    format!("cards:opt:{card_id}:{idx}")
}

/// Full `custom_id` for incrementing a counter: `cards:inc:<card_id>:<idx>`.
pub fn inc_button_id(card_id: i64, idx: usize) -> String {
    format!("cards:inc:{card_id}:{idx}")
}

/// Full `custom_id` for decrementing a counter: `cards:dec:<card_id>:<idx>`.
pub fn dec_button_id(card_id: i64, idx: usize) -> String {
    format!("cards:dec:{card_id}:{idx}")
}

/// Full `custom_id` for resetting a counter card: `cards:reset:<card_id>`.
pub fn reset_button_id(card_id: i64) -> String {
    format!("cards:reset:{card_id}")
}

/// Full `custom_id` for confirming a counter reset: `cards:reset_yes:<card_id>`.
pub fn reset_confirm_button_id(card_id: i64) -> String {
    format!("cards:reset_yes:{card_id}")
}

/// Full `custom_id` for cancelling a counter reset: `cards:reset_no:<card_id>`.
pub fn reset_cancel_button_id(card_id: i64) -> String {
    format!("cards:reset_no:{card_id}")
}

/// Full `custom_id` for previous page on a reveal card: `cards:prev:<card_id>`.
pub fn prev_button_id(card_id: i64) -> String {
    format!("cards:prev:{card_id}")
}

/// Full `custom_id` for next page on a reveal card: `cards:next:<card_id>`.
pub fn next_button_id(card_id: i64) -> String {
    format!("cards:next:{card_id}")
}

/// Full `custom_id` for toggling a single-item reveal card: `cards:rev:<card_id>`.
pub fn reveal_button_id(card_id: i64) -> String {
    format!("cards:rev:{card_id}")
}

/// Full `custom_id` for privately peeking a hidden reveal card: `cards:peek:<card_id>`.
pub fn peek_button_id(card_id: i64) -> String {
    format!("cards:peek:{card_id}")
}

/// Full `custom_id` for jumping to a page on a 6–12 page reveal deck: `cards:jump:<card_id>`.
pub fn jump_menu_id(card_id: i64) -> String {
    format!("cards:jump:{card_id}")
}

/// Full `custom_id` for the close button: `cards:close:<card_id>`.
pub fn close_button_id(card_id: i64) -> String {
    format!("cards:close:{card_id}")
}

/// Full `custom_id` for the reopen button: `cards:reopen:<card_id>`.
pub fn reopen_button_id(card_id: i64) -> String {
    format!("cards:reopen:{card_id}")
}

/// Full `custom_id` for checking one's own vote on an anonymous poll: `cards:myvote:<card_id>`.
pub fn my_vote_button_id(card_id: i64) -> String {
    format!("cards:myvote:{card_id}")
}

/// Full `custom_id` for viewing the full voter/roster breakdown: `cards:voters:<card_id>`.
pub fn voters_button_id(card_id: i64) -> String {
    format!("cards:voters:{card_id}")
}

/// Parses the suffix after `cards:` into an [`Action`].
pub fn parse_action(action: &str) -> Option<Action> {
    if let Some(rest) = action.strip_prefix("opt:") {
        let (card_id, idx) = parse_card_idx(rest)?;
        return Some(Action::Option { card_id, idx });
    }
    if let Some(rest) = action.strip_prefix("inc:") {
        let (card_id, idx) = parse_card_idx(rest)?;
        return Some(Action::Increment { card_id, idx });
    }
    if let Some(rest) = action.strip_prefix("dec:") {
        let (card_id, idx) = parse_card_idx(rest)?;
        return Some(Action::Decrement { card_id, idx });
    }
    if let Some(card_str) = action.strip_prefix("reset:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::Reset { card_id });
    }
    if let Some(card_str) = action.strip_prefix("reset_yes:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::ResetConfirm { card_id });
    }
    if let Some(card_str) = action.strip_prefix("reset_no:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::ResetCancel { card_id });
    }
    if let Some(card_str) = action.strip_prefix("prev:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::PrevPage { card_id });
    }
    if let Some(card_str) = action.strip_prefix("next:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::NextPage { card_id });
    }
    if let Some(card_str) = action.strip_prefix("rev:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::ToggleReveal { card_id });
    }
    if let Some(card_str) = action.strip_prefix("peek:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::Peek { card_id });
    }
    if let Some(card_str) = action.strip_prefix("jump:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::JumpPage { card_id });
    }
    if let Some(page_str) = action.strip_prefix("dpage:") {
        return page_str.parse().ok().map(|page| Action::DashPage { page });
    }
    if let Some(page_str) = action.strip_prefix("dsel:") {
        return page_str
            .parse()
            .ok()
            .map(|page| Action::DashSelect { page });
    }
    if let Some(rest) = action.strip_prefix("dclose:") {
        let (card_id, page) = parse_card_idx(rest)?;
        return Some(Action::DashClose { card_id, page });
    }
    if let Some(rest) = action.strip_prefix("dreopen:") {
        let (card_id, page) = parse_card_idx(rest)?;
        return Some(Action::DashReopen { card_id, page });
    }
    if let Some(card_str) = action.strip_prefix("close:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::Close { card_id });
    }
    if let Some(card_str) = action.strip_prefix("reopen:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::Reopen { card_id });
    }
    if let Some(card_str) = action.strip_prefix("myvote:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::MyVote { card_id });
    }
    if let Some(card_str) = action.strip_prefix("voters:") {
        return parse_positive_card_id(card_str).map(|card_id| Action::Voters { card_id });
    }
    None
}

fn parse_card_idx(rest: &str) -> Option<(i64, usize)> {
    let (card_str, idx_str) = rest.split_once(':')?;
    let card_id = parse_positive_card_id(card_str)?;
    let idx = idx_str.parse::<usize>().ok()?;
    Some((card_id, idx))
}

fn parse_positive_card_id(raw: &str) -> Option<i64> {
    let id = raw.parse::<i64>().ok()?;
    (id > 0).then_some(id)
}

/// Renders an interactive card as a Discord Components V2 [`Draft`].
///
/// Never sets top-level `content` or `embeds` (Discord rejects V2 messages that carry either).
pub fn render_card(view: &CardView) -> Draft {
    let card = &view.card;
    let accent = if card.closed {
        ACCENT_CLOSED
    } else {
        match card.kind {
            CardKind::Poll => ACCENT_POLL,
            CardKind::Rsvp => ACCENT_RSVP,
            CardKind::Checklist => ACCENT_CHECKLIST,
            CardKind::Counter => ACCENT_COUNTER,
            CardKind::Reveal => ACCENT_REVEAL,
            CardKind::Teams => ACCENT_TEAMS,
        }
    };

    let children = match card.kind {
        CardKind::Poll => build_poll_children(card, &view.responses),
        CardKind::Rsvp => build_rsvp_children(card, &view.responses),
        CardKind::Checklist => build_checklist_children(card, &view.responses),
        CardKind::Counter => build_counter_children(card),
        CardKind::Reveal => build_reveal_children(card),
        CardKind::Teams => build_teams_children(card, &view.responses),
    };

    Draft::new()
        .v2()
        .components(vec![v2_container(Some(accent), children)])
        .allowed_mentions(no_pings())
}

fn build_poll_children(card: &Card, responses: &[CardResponse]) -> Vec<Component> {
    let mut header = format!("## 📊 {}", escape_inline_md(&card.title));
    if let Some(desc) = card.description.as_deref().filter(|d| !d.trim().is_empty()) {
        header.push('\n');
        header.push_str(desc.trim());
    }
    let mut tags = vec![if card.multi_select {
        "Multi-select"
    } else {
        "Single-choice"
    }];
    if card.anonymous {
        tags.push("Anonymous");
    }
    if card.closed {
        tags.push("🔒 Closed");
    }
    header.push_str(&format!("\n*{}*", tags.join(" · ")));

    let total_votes = responses.len();
    let unique_voters: HashSet<u64> = responses.iter().map(|r| r.user_id).collect();
    let voters_per_option: Vec<Vec<&str>> = (0..card.options.len())
        .map(|idx| {
            responses
                .iter()
                .filter(|r| r.option_idx == idx)
                .map(|r| r.user_name.as_str())
                .collect()
        })
        .collect();
    let max_votes = voters_per_option.iter().map(Vec::len).max().unwrap_or(0);
    let any_truncated =
        !card.anonymous && voters_per_option.iter().any(|v| v.len() > MAX_NAMES_SHOWN);

    let pct_denom = if card.multi_select {
        unique_voters.len()
    } else {
        total_votes
    };
    let option_rows: Vec<(String, Vec<&str>)> = card
        .options
        .iter()
        .enumerate()
        .zip(voters_per_option)
        .map(|((idx, option), voters)| {
            let (bar, pct) = progress_bar(voters.len(), pct_denom, BAR_WIDTH);
            let winner = if card.closed && max_votes > 0 && voters.len() == max_votes {
                "🏆 "
            } else {
                ""
            };
            let line = format!(
                "{}. {winner}**{}** — `{bar}` {pct}% ({})",
                idx + 1,
                escape_inline_md(option),
                voters.len()
            );
            (line, voters)
        })
        .collect();

    let vote_word = plural(total_votes, "vote", "votes");
    let voter_word = plural(unique_voters.len(), "voter", "voters");
    let footer = if card.closed {
        format!(
            "-# 🔒 **Closed** · Card #{} · by <@{}> · Final tally: {total_votes} {vote_word} from {} {voter_word}",
            card.id,
            card.creator_id,
            unique_voters.len()
        )
    } else {
        format!(
            "-# Card #{} · by <@{}> · {total_votes} {vote_word} · {} {voter_word} · Click again to remove vote",
            card.id,
            card.creator_id,
            unique_voters.len()
        )
    };

    let header_chars = header.chars().count();
    let body_budget = MAX_V2_TEXT_CHARS.saturating_sub(header_chars);
    let (mut body, body_truncated) =
        build_poll_body(&option_rows, &footer, card.anonymous, body_budget);
    let any_truncated = any_truncated || body_truncated;
    clamp_v2_texts(&mut header, &mut body, &footer);

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
    ];

    // Up to 8 options wrapped cleanly across ActionRows of up to 4 buttons each.
    let style = if card.closed {
        ButtonStyle::Secondary
    } else {
        ButtonStyle::Primary
    };
    for chunk in balanced_chunks(card.options.len(), 4) {
        let row_buttons = chunk.into_iter().map(|idx| {
            let raw_label = format!("{}. {}", idx + 1, sanitize_inline(&card.options[idx]));
            button(
                option_button_id(card.id, idx),
                truncate_label(&raw_label, MAX_BUTTON_LABEL_CHARS),
                style,
            )
            .disabled(card.closed)
        });
        children.push(buttons(row_buttons));
    }

    let mut control_btns = Vec::new();
    if card.anonymous {
        control_btns.push(
            button(
                my_vote_button_id(card.id),
                "My vote",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("👁️")),
        );
    } else if any_truncated {
        control_btns.push(
            button(voters_button_id(card.id), "Voters", ButtonStyle::Secondary).emoji(emoji("👥")),
        );
    }
    control_btns.push(close_or_reopen_button(card));
    children.push(buttons(control_btns));
    children
}

fn build_rsvp_children(card: &Card, responses: &[CardResponse]) -> Vec<Component> {
    let going: Vec<&str> = responses
        .iter()
        .filter(|r| r.option_idx == 0)
        .map(|r| r.user_name.as_str())
        .collect();
    let maybe: Vec<&str> = responses
        .iter()
        .filter(|r| r.option_idx == 1)
        .map(|r| r.user_name.as_str())
        .collect();
    let cant: Vec<&str> = responses
        .iter()
        .filter(|r| r.option_idx == 2)
        .map(|r| r.user_name.as_str())
        .collect();

    let mut header = format!("## 📅 {}", escape_inline_md(&card.title));
    if let Some(desc) = card.description.as_deref().filter(|d| !d.trim().is_empty()) {
        header.push('\n');
        header.push_str(desc.trim());
    }
    let mut meta = Vec::new();
    if let Some(cap) = card.max_per_option {
        if going.len() >= cap as usize {
            meta.push(format!(
                "Capacity: **{}/{cap}** Going *(Full)*",
                going.len()
            ));
        } else {
            meta.push(format!("Capacity: **{}/{cap}** Going", going.len()));
        }
    }
    if card.closed {
        meta.push("🔒 **Closed**".to_string());
    }
    if !meta.is_empty() {
        header.push('\n');
        header.push_str(&meta.join(" · "));
    }

    let going_heading = match card.max_per_option {
        Some(cap) => format!("✅ **Going** ({}/{cap})", going.len()),
        None => format!("✅ **Going** ({})", going.len()),
    };
    let total = responses.len();
    let any_truncated = [going.len(), maybe.len(), cant.len()]
        .into_iter()
        .any(|n| n > MAX_NAMES_SHOWN);
    let footer = if card.closed {
        format!(
            "-# 🔒 **Closed** · Card #{} · by <@{}> · Final: {} going, {} maybe, {} can't make it",
            card.id,
            card.creator_id,
            going.len(),
            maybe.len(),
            cant.len()
        )
    } else {
        format!(
            "-# Card #{} · by <@{}> · {total} {}",
            card.id,
            card.creator_id,
            plural(total, "response", "responses")
        )
    };

    let body_budget = MAX_V2_TEXT_CHARS.saturating_sub(header.chars().count());
    let (mut body, body_truncated) =
        build_rsvp_body(&going_heading, &going, &maybe, &cant, &footer, body_budget);
    let any_truncated = any_truncated || body_truncated;
    clamp_v2_texts(&mut header, &mut body, &footer);

    let going_full = card
        .max_per_option
        .is_some_and(|cap| going.len() >= cap as usize);
    let rsvp_row = buttons([
        button(
            option_button_id(card.id, 0),
            if going_full { "Going (Full)" } else { "Going" },
            if card.closed || going_full {
                ButtonStyle::Secondary
            } else {
                ButtonStyle::Success
            },
        )
        .emoji(emoji("✅"))
        .disabled(card.closed),
        button(
            option_button_id(card.id, 1),
            "Maybe",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("❔"))
        .disabled(card.closed),
        button(
            option_button_id(card.id, 2),
            "Can't make it",
            if card.closed {
                ButtonStyle::Secondary
            } else {
                ButtonStyle::Danger
            },
        )
        .emoji(emoji("❌"))
        .disabled(card.closed),
    ]);

    let mut control_btns = Vec::new();
    if any_truncated {
        control_btns.push(
            button(voters_button_id(card.id), "Roster", ButtonStyle::Secondary).emoji(emoji("👥")),
        );
    }
    control_btns.push(close_or_reopen_button(card));

    vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
        rsvp_row,
        buttons(control_btns),
    ]
}

fn build_checklist_children(card: &Card, responses: &[CardResponse]) -> Vec<Component> {
    let claimed_count = (0..card.options.len())
        .filter(|&idx| responses.iter().any(|r| r.option_idx == idx))
        .count();

    let mut header = format!("## 📋 {}", escape_inline_md(&card.title));
    if let Some(desc) = card.description.as_deref().filter(|d| !d.trim().is_empty()) {
        header.push('\n');
        header.push_str(desc.trim());
    }
    let progress = if card.closed {
        format!(
            "*{claimed_count}/{} claimed · 🔒 Closed*",
            card.options.len()
        )
    } else {
        format!("*{claimed_count}/{} claimed*", card.options.len())
    };
    header.push('\n');
    header.push_str(&progress);

    let mut lines = Vec::with_capacity(card.options.len() + 2);
    for (idx, item) in card.options.iter().enumerate() {
        let claimant = responses.iter().find(|r| r.option_idx == idx);
        let item_clean = escape_inline_md(item);
        match claimant {
            Some(resp) => {
                lines.push(format!(
                    "{}. ✅ **{item_clean}** — {}",
                    idx + 1,
                    escape_markdown(&resp.user_name)
                ));
            }
            None => {
                lines.push(format!("{}. ⬜ **{item_clean}** — *unclaimed*", idx + 1));
            }
        }
    }

    let footer = if card.closed {
        format!(
            "-# 🔒 **Closed** · Card #{} · by <@{}> · Final: {claimed_count}/{} claimed",
            card.id,
            card.creator_id,
            card.options.len()
        )
    } else {
        format!(
            "-# Card #{} · by <@{}> · Click an item to claim or unclaim it",
            card.id, card.creator_id
        )
    };
    lines.push(String::new());
    lines.push(footer.clone());

    let mut body = lines.join("\n");
    clamp_v2_texts(&mut header, &mut body, &footer);

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
    ];

    // Up to 10 checklist items across up to 2 ActionRows (<= 5 buttons per row).
    for chunk in balanced_chunks(card.options.len(), 5) {
        let row_buttons = chunk.into_iter().map(|idx| {
            let claimed = responses.iter().any(|r| r.option_idx == idx);
            let raw_label = format!("{}. {}", idx + 1, sanitize_inline(&card.options[idx]));
            let style = if card.closed || !claimed {
                ButtonStyle::Secondary
            } else {
                ButtonStyle::Success
            };
            button(
                option_button_id(card.id, idx),
                truncate_label(&raw_label, MAX_BUTTON_LABEL_CHARS),
                style,
            )
            .emoji(emoji(if claimed { "✅" } else { "⬜" }))
            .disabled(card.closed)
        });
        children.push(buttons(row_buttons));
    }

    children.push(close_row(card));
    children
}

fn build_counter_children(card: &Card) -> Vec<Component> {
    let mut header = format!("## 🔢 {}", escape_inline_md(&card.title));
    if let Some(desc) = card.description.as_deref().filter(|d| !d.trim().is_empty()) {
        header.push('\n');
        header.push_str(desc.trim());
    }
    let mut tags = vec!["Live Counter"];
    if card.closed {
        tags.push("🔒 Closed");
    }
    header.push_str(&format!("\n*{}*", tags.join(" · ")));

    let counts: Vec<i64> = (0..card.options.len())
        .map(|i| card.state.counts.get(i).copied().unwrap_or(0))
        .collect();
    let max_pos = counts.iter().copied().filter(|&v| v > 0).max().unwrap_or(0) as usize;
    let show_bars = card.options.len() >= 2 && max_pos > 0;

    let mut lines = Vec::with_capacity(card.options.len() + 3);
    for (idx, label) in card.options.iter().enumerate() {
        let count = counts[idx];
        let clean = escape_inline_md(label);
        if show_bars {
            let filled_val = count.max(0) as usize;
            let (bar, _) = progress_bar(filled_val, max_pos, BAR_WIDTH);
            lines.push(format!("{}. **{clean}** — `{bar}` **{count}**", idx + 1));
        } else {
            lines.push(format!("{}. **{clean}** — **{count}**", idx + 1));
        }
    }

    let actor_note = card
        .state
        .last_actor
        .as_deref()
        .map(|a| format!(" · Last updated by {}", escape_markdown(a)))
        .unwrap_or_default();
    let footer = if card.closed {
        format!(
            "-# 🔒 **Closed** · Card #{} · by <@{}>{actor_note}",
            card.id, card.creator_id
        )
    } else {
        format!(
            "-# Card #{} · by <@{}>{actor_note} · Click + / − to adjust",
            card.id, card.creator_id
        )
    };
    lines.push(String::new());
    lines.push(footer.clone());

    let mut body = lines.join("\n");
    clamp_v2_texts(&mut header, &mut body, &footer);

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
    ];

    // Use 1 counter per row for <= 3 counters (clean mobile layout), 2 per row for 4–6.
    let single = card.options.len() == 1;
    let per_row = if card.options.len() <= 3 { 1 } else { 2 };
    for chunk in balanced_chunks(card.options.len(), per_row) {
        let mut row_btns = Vec::with_capacity(chunk.len() * 2);
        for idx in chunk {
            let short = sanitize_inline(&card.options[idx]);
            let dec_label = if single {
                "−1".to_string()
            } else {
                truncate_label(&format!("− {short}"), 28)
            };
            let inc_label = if single {
                "+1".to_string()
            } else {
                truncate_label(&format!("+ {short}"), 28)
            };
            row_btns.push(
                button(
                    dec_button_id(card.id, idx),
                    dec_label,
                    ButtonStyle::Secondary,
                )
                .disabled(card.closed),
            );
            row_btns.push(
                button(
                    inc_button_id(card.id, idx),
                    inc_label,
                    if card.closed {
                        ButtonStyle::Secondary
                    } else {
                        ButtonStyle::Primary
                    },
                )
                .disabled(card.closed),
            );
        }
        children.push(buttons(row_btns));
    }

    // Footer row: Reset (creator/admin) + Close/Reopen
    children.push(buttons([
        button(reset_button_id(card.id), "Reset", ButtonStyle::Secondary)
            .emoji(emoji("🔄"))
            .disabled(card.closed),
        close_or_reopen_button(card),
    ]));
    children
}

fn build_reveal_children(card: &Card) -> Vec<Component> {
    let is_single_spoiler = card.options.len() <= 1;
    let total_pages = card.options.len().max(1);
    let page = card.state.page.min(total_pages - 1);

    let mut header = format!(
        "## {} {}",
        if is_single_spoiler { "👁️" } else { "📖" },
        escape_inline_md(&card.title)
    );
    if let Some(desc) = card.description.as_deref().filter(|d| !d.trim().is_empty()) {
        header.push('\n');
        header.push_str(desc.trim());
    }
    let subtitle = if is_single_spoiler {
        let state_tag = if card.state.revealed {
            "Revealed"
        } else {
            "Hidden spoiler"
        };
        if card.closed {
            format!("*{state_tag} · 🔒 Closed*")
        } else {
            format!("*{state_tag}*")
        }
    } else if card.closed {
        format!("*Page {} of {total_pages} · 🔒 Closed*", page + 1)
    } else {
        format!("*Page {} of {total_pages}*", page + 1)
    };
    header.push('\n');
    header.push_str(&subtitle);

    let content_text = if is_single_spoiler {
        if card.state.revealed {
            card.options
                .first()
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "*Nothing to reveal*".to_string())
        } else {
            "*Click **Reveal** below to show the hidden content.*".to_string()
        }
    } else {
        card.options
            .get(page)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };

    let footer = if card.closed {
        format!(
            "-# 🔒 **Closed** · Card #{} · by <@{}>",
            card.id, card.creator_id
        )
    } else if is_single_spoiler {
        format!(
            "-# Card #{} · by <@{}> · Click Reveal / Hide to toggle",
            card.id, card.creator_id
        )
    } else {
        format!(
            "-# Card #{} · by <@{}> · Use Prev / Next to browse ({}/{total_pages})",
            card.id,
            card.creator_id,
            page + 1
        )
    };
    let mut body = format!("{content_text}\n\n{footer}");
    clamp_v2_texts(&mut header, &mut body, &footer);

    let controls = if is_single_spoiler {
        let (rev_label, rev_emoji, rev_style) = if card.state.revealed {
            ("Hide", "🙈", ButtonStyle::Secondary)
        } else {
            (
                "Reveal",
                "👁️",
                if card.closed {
                    ButtonStyle::Secondary
                } else {
                    ButtonStyle::Primary
                },
            )
        };
        let mut row = vec![
            button(reveal_button_id(card.id), rev_label, rev_style)
                .emoji(emoji(rev_emoji))
                .disabled(card.closed),
        ];
        if !card.state.revealed && !card.closed {
            row.push(
                button(peek_button_id(card.id), "Peek", ButtonStyle::Secondary).emoji(emoji("🔍")),
            );
        }
        row.push(close_or_reopen_button(card));
        buttons(row)
    } else {
        buttons([
            button(prev_button_id(card.id), "Prev", ButtonStyle::Secondary)
                .emoji(emoji("◀️"))
                .disabled(card.closed),
            button(
                next_button_id(card.id),
                "Next",
                if card.closed {
                    ButtonStyle::Secondary
                } else {
                    ButtonStyle::Primary
                },
            )
            .emoji(emoji("▶️"))
            .disabled(card.closed),
            close_or_reopen_button(card),
        ])
    };

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
        controls,
    ];
    if !is_single_spoiler && total_pages >= 6 && !card.closed {
        let opts = card.options.iter().enumerate().map(|(idx, text)| {
            let snippet = shorten(&sanitize_inline(text), 80);
            menu_option(format!("Page {}", idx + 1), idx.to_string())
                .description(snippet)
                .default(idx == page)
        });
        let select = menu(jump_menu_id(card.id), opts).placeholder("Jump to page…");
        children.push(menu_row(select));
    }
    children
}

/// Ephemeral preview of a hidden single-item `reveal` card so a user can peek privately
/// without spoiling the channel.
pub fn render_peek_ephemeral(card: &Card) -> Draft {
    let secret = card
        .options
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("*Nothing to reveal*");
    let text = format!(
        "🔍 **{}** *(private peek)*\n\n{secret}",
        escape_inline_md(&card.title)
    );
    Draft::new()
        .content(truncate_chars(&text, 2000))
        .allowed_mentions(no_pings())
        .ephemeral()
}

fn build_teams_children(card: &Card, responses: &[CardResponse]) -> Vec<Component> {
    let mut header = format!("## 🛡️ {}", escape_inline_md(&card.title));
    if let Some(desc) = card.description.as_deref().filter(|d| !d.trim().is_empty()) {
        header.push('\n');
        header.push_str(desc.trim());
    }
    let mut tags = vec![if card.multi_select {
        "Multi-role signup"
    } else {
        "Pick a team"
    }];
    let cap_tag = card
        .max_per_option
        .map(|cap| format!("Max {cap} per group"));
    if let Some(ref c) = cap_tag {
        tags.push(c.as_str());
    }
    if card.closed {
        tags.push("🔒 Closed");
    }
    header.push_str(&format!("\n*{}*", tags.join(" · ")));

    let unique_members: HashSet<u64> = responses.iter().map(|r| r.user_id).collect();
    let option_rows: Vec<(String, Vec<&str>)> = card
        .options
        .iter()
        .enumerate()
        .map(|(idx, team)| {
            let members: Vec<&str> = responses
                .iter()
                .filter(|r| r.option_idx == idx)
                .map(|r| r.user_name.as_str())
                .collect();
            let count_tag = match card.max_per_option {
                Some(cap) => format!("**({}/{cap})**", members.len()),
                None => format!("**({})**", members.len()),
            };
            let line = format!("{}. **{}** {count_tag}", idx + 1, escape_inline_md(team));
            (line, members)
        })
        .collect();

    let any_truncated = option_rows.iter().any(|(_, m)| m.len() > MAX_NAMES_SHOWN);

    let footer = if card.closed {
        format!(
            "-# 🔒 **Closed** · Card #{} · by <@{}> · Final: {} {} signed up",
            card.id,
            card.creator_id,
            unique_members.len(),
            plural(unique_members.len(), "member", "members")
        )
    } else {
        format!(
            "-# Card #{} · by <@{}> · {} {} signed up · Click a group to join or leave",
            card.id,
            card.creator_id,
            unique_members.len(),
            plural(unique_members.len(), "member", "members")
        )
    };

    let body_budget = MAX_V2_TEXT_CHARS.saturating_sub(header.chars().count());
    let (mut body, body_truncated) = build_poll_body(&option_rows, &footer, false, body_budget);
    let any_truncated = any_truncated || body_truncated;
    clamp_v2_texts(&mut header, &mut body, &footer);

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
    ];

    for chunk in balanced_chunks(card.options.len(), 4) {
        let row_buttons = chunk.into_iter().map(|idx| {
            let count = responses.iter().filter(|r| r.option_idx == idx).count();
            let full = card.max_per_option.is_some_and(|cap| count >= cap as usize);
            let raw_label = format!("{}. {}", idx + 1, sanitize_inline(&card.options[idx]));
            button(
                option_button_id(card.id, idx),
                truncate_label(&raw_label, MAX_BUTTON_LABEL_CHARS),
                if card.closed || full {
                    ButtonStyle::Secondary
                } else {
                    ButtonStyle::Primary
                },
            )
            .disabled(card.closed)
        });
        children.push(buttons(row_buttons));
    }

    let mut control_btns = Vec::new();
    if any_truncated {
        control_btns.push(
            button(voters_button_id(card.id), "Roster", ButtonStyle::Secondary).emoji(emoji("👥")),
        );
    }
    control_btns.push(close_or_reopen_button(card));
    children.push(buttons(control_btns));
    children
}

fn close_or_reopen_button(card: &Card) -> twilight_util::builder::message::ButtonBuilder {
    if card.closed {
        button(reopen_button_id(card.id), "Reopen", ButtonStyle::Secondary).emoji(emoji("🔓"))
    } else {
        button(close_button_id(card.id), "Close", ButtonStyle::Secondary).emoji(emoji("🔒"))
    }
}

fn close_row(card: &Card) -> Component {
    buttons([close_or_reopen_button(card)])
}

/// Ephemeral reply showing a voter's own selection(s) on an anonymous poll.
pub fn render_my_vote_ephemeral(view: &CardView, user_id: u64) -> Draft {
    let mut picked: Vec<String> = view
        .responses
        .iter()
        .filter(|r| r.user_id == user_id)
        .filter_map(|r| {
            view.card
                .options
                .get(r.option_idx)
                .map(|opt| format!("{}. **{}**", r.option_idx + 1, sanitize_inline(opt)))
        })
        .collect();
    picked.sort();
    picked.dedup();

    let text = if picked.is_empty() {
        format!(
            "You haven't voted on **{}** yet.",
            sanitize_inline(&view.card.title)
        )
    } else {
        format!(
            "Your vote on **{}**:\n{}",
            sanitize_inline(&view.card.title),
            picked.join("\n")
        )
    };
    Draft::new()
        .content(truncate_chars(&text, 2000))
        .allowed_mentions(no_pings())
        .ephemeral()
}

/// Ephemeral full breakdown of voters (Poll) or roster (RSVP / Teams) for non-anonymous cards.
pub fn render_voters_ephemeral(view: &CardView) -> Draft {
    let heading = match view.card.kind {
        CardKind::Poll => format!("👥 **Voters — {}**", sanitize_inline(&view.card.title)),
        _ => format!("👥 **Roster — {}**", sanitize_inline(&view.card.title)),
    };
    let mut lines = vec![heading];
    for (idx, opt) in view.card.options.iter().enumerate() {
        let names: Vec<String> = view
            .responses
            .iter()
            .filter(|r| r.option_idx == idx)
            .map(|r| escape_markdown(&r.user_name))
            .collect();
        let list = if names.is_empty() {
            "*None*".to_string()
        } else {
            names.join(", ")
        };
        lines.push(format!(
            "\n**{}** ({})\n{list}",
            sanitize_inline(opt),
            names.len()
        ));
    }
    Draft::new()
        .content(truncate_chars(&lines.join("\n"), 2000))
        .allowed_mentions(no_pings())
        .ephemeral()
}

/// Ephemeral 2-step confirmation shown when the creator/admin clicks `🔄 Reset` on a counter.
pub fn render_reset_confirm_ephemeral(card: &Card) -> Draft {
    let text = format!(
        "⚠️ **Reset all counters on \"{}\"?**\nThis will set every tally back to `0`.",
        sanitize_inline(&card.title)
    );
    Draft::new()
        .content(truncate_chars(&text, 2000))
        .components(vec![buttons([
            button(
                reset_confirm_button_id(card.id),
                "⚠️ Confirm Reset",
                ButtonStyle::Danger,
            ),
            button(
                reset_cancel_button_id(card.id),
                "Cancel",
                ButtonStyle::Secondary,
            ),
        ])])
        .allowed_mentions(no_pings())
        .ephemeral()
}

/// Builds a Unicode progress bar (`█` / `░`) and rounded integer percentage.
pub fn progress_bar(count: usize, total: usize, width: usize) -> (String, u8) {
    if total == 0 || width == 0 {
        return ("░".repeat(width), 0);
    }
    let pct = ((count * 100 + total / 2) / total).min(100) as u8;
    let filled = ((count * width + total / 2) / total).min(width);
    let mut bar = String::with_capacity(width * 3);
    for _ in 0..filled {
        bar.push('█');
    }
    for _ in filled..width {
        bar.push('░');
    }
    (bar, pct)
}

/// Splits `0..total` into balanced rows, each of length `<= max_per_row`.
fn balanced_chunks(total: usize, max_per_row: usize) -> Vec<Vec<usize>> {
    if total == 0 || max_per_row == 0 {
        return Vec::new();
    }
    let rows = total.div_ceil(max_per_row);
    let base = total / rows;
    let extra = total % rows;
    let mut out = Vec::with_capacity(rows);
    let mut cursor = 0;
    for r in 0..rows {
        let len = base + usize::from(r < extra);
        out.push((cursor..cursor + len).collect());
        cursor += len;
    }
    out
}

/// Truncates a button label safely on a Unicode char boundary, always within Discord's
/// 80-character limit.
pub fn truncate_label(text: &str, max_chars: usize) -> String {
    let cap = max_chars.clamp(1, 80);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "•".to_string();
    }
    let count = trimmed.chars().count();
    if count <= cap {
        return trimmed.to_string();
    }
    if cap == 1 {
        return "…".to_string();
    }
    let mut out: String = trimmed.chars().take(cap - 1).collect();
    out.push('…');
    out
}

/// Renders the `/dashboard → 🃏 Cards` tab (paginated list of open & recent cards with
/// jump links, tallies, and creator/admin Close/Reopen controls).
pub fn render_dashboard_list(
    cards: &[CardSummary],
    page: usize,
    selected: Option<&CardSummary>,
    caller_id: u64,
    is_admin: bool,
    note: Option<&str>,
) -> Draft {
    const DASH_PAGE_SIZE: usize = 8;
    let mut text = note.map(|n| format!("{n}\n\n")).unwrap_or_default();
    if cards.is_empty() {
        text.push_str(
            "### 🃏 Interactive Cards\nNo interactive cards here yet. Ask Vivy in chat to create a poll, RSVP, checklist, counter, reveal, or team signup!",
        );
        return Draft::new()
            .v2()
            .ephemeral()
            .components(vec![v2_container(
                Some(VIVY_TEAL),
                vec![
                    v2_text(text),
                    v2_separator(),
                    buttons([
                        button("cards:dpage:0", "Refresh", ButtonStyle::Secondary)
                            .emoji(emoji("🔄")),
                        dashboard_back_button(),
                    ]),
                ],
            )])
            .allowed_mentions(no_pings());
    }

    let total = cards.len();
    let total_pages = total.div_ceil(DASH_PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * DASH_PAGE_SIZE;
    let slice = &cards[start..(start + DASH_PAGE_SIZE).min(total)];

    if total_pages > 1 {
        text.push_str(&format!(
            "### 🃏 Interactive Cards — Page {}/{total_pages} ({total} total)\n",
            page + 1
        ));
    } else {
        text.push_str(&format!("### 🃏 Interactive Cards ({total})\n"));
    }

    for card in slice {
        let icon = kind_emoji(card.kind);
        let status = if card.closed { "🔒" } else { "🟢" };
        let title = escape_inline_md(&shorten(&card.title, 60));
        let jump = card
            .message_id
            .map(|mid| {
                let url = message_link(
                    card.guild_id.map(GuildId::new),
                    crate::util::discord::ChannelId::new(card.channel_id),
                    MessageId::new(mid),
                );
                format!(" · [jump](<{url}>)")
            })
            .unwrap_or_default();
        let tally = if card.response_count > 0 {
            format!(
                " · {} {}",
                card.unique_respondents,
                plural(card.unique_respondents, "user", "users")
            )
        } else {
            String::new()
        };
        text.push_str(&format!(
            "{status} {icon} **#{}** {title}{tally}{jump}\n",
            card.id
        ));
    }

    if let Some(sel) = selected {
        let status = if sel.closed { "Closed" } else { "Open" };
        text.push_str(&format!(
            "\n**Selected:** #{} — **{}** ({}, {status}, by <@{}>, created <t:{}:R>)",
            sel.id,
            escape_inline_md(&shorten(&sel.title, 80)),
            sel.kind.as_str(),
            sel.creator_id,
            sel.created_at
        ));
    }

    let opts = slice.iter().map(|c| {
        let status = if c.closed { "Closed" } else { "Open" };
        menu_option(
            shorten(&format!("#{} · {}", c.id, sanitize_inline(&c.title)), 100),
            c.id.to_string(),
        )
        .emoji(emoji(kind_emoji(c.kind)))
        .description(format!(
            "{} · {status} · {} responses",
            c.kind.as_str(),
            c.response_count
        ))
        .default(selected.is_some_and(|s| s.id == c.id))
    });
    let select =
        menu(format!("cards:dsel:{page}"), opts).placeholder("Select a card to close or reopen…");

    let mut children = vec![
        v2_text(truncate_chars(&text, MAX_V2_TEXT_CHARS)),
        v2_separator(),
        menu_row(select),
    ];

    if total_pages > 1 {
        children.push(buttons([
            button(
                format!("cards:dpage:{}", page.saturating_sub(1)),
                "◀ Prev",
                ButtonStyle::Secondary,
            )
            .disabled(page == 0),
            button(
                format!("cards:dnoop:{page}"),
                format!("Page {} / {total_pages}", page + 1),
                ButtonStyle::Secondary,
            )
            .disabled(true),
            button(
                format!("cards:dpage:{}", (page + 1).min(total_pages - 1)),
                "Next ▶",
                ButtonStyle::Secondary,
            )
            .disabled(page + 1 >= total_pages),
        ]));
    }

    let mut action_btns = Vec::new();
    if let Some(sel) = selected {
        let can_toggle = caller_id == sel.creator_id || is_admin;
        if can_toggle {
            if sel.closed {
                action_btns.push(
                    button(
                        format!("cards:dreopen:{}:{page}", sel.id),
                        format!("Reopen #{}", sel.id),
                        ButtonStyle::Success,
                    )
                    .emoji(emoji("🔓")),
                );
            } else {
                action_btns.push(
                    button(
                        format!("cards:dclose:{}:{page}", sel.id),
                        format!("Close #{}", sel.id),
                        ButtonStyle::Danger,
                    )
                    .emoji(emoji("🔒")),
                );
            }
        }
    }
    action_btns.push(
        button(
            format!("cards:dpage:{page}"),
            "Refresh",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
    );
    action_btns.push(dashboard_back_button());
    children.push(buttons(action_btns));

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(VIVY_TEAL), children)])
        .allowed_mentions(no_pings())
}

fn kind_emoji(kind: CardKind) -> &'static str {
    match kind {
        CardKind::Poll => "📊",
        CardKind::Rsvp => "📅",
        CardKind::Checklist => "📋",
        CardKind::Counter => "🔢",
        CardKind::Reveal => "📖",
        CardKind::Teams => "🛡️",
    }
}

fn sanitize_inline(text: &str) -> String {
    text.replace(['\n', '\r'], " ").trim().to_string()
}

/// Escapes inline Markdown emphasis/formatting (`*`, `_`, `` ` ``, `~`) in user-provided
/// card titles and options so they render cleanly inside `**bold**` and `## headings`.
fn escape_inline_md(text: &str) -> String {
    let clean = sanitize_inline(text);
    let mut out = String::with_capacity(clean.len());
    for ch in clean.chars() {
        if matches!(ch, '\\' | '*' | '_' | '~' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Sanitizes an untrusted display name for inline Markdown so characters like `*`, `_`,
/// `` ` ``, `~`, `|`, `>`, `[`, `]`, and `\` cannot inject formatting or masked links.
pub(super) fn escape_markdown(text: &str) -> String {
    let clean = sanitize_inline(text);
    let mut out = String::with_capacity(clean.len());
    for ch in clean.chars() {
        if matches!(ch, '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '[' | ']') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn format_names(names: &[&str], limit: usize) -> String {
    if limit == 0 {
        return format!("(+{} more)", names.len());
    }
    let shown: Vec<String> = names
        .iter()
        .take(limit)
        .map(|n| escape_markdown(n))
        .collect();
    if names.len() > limit {
        format!("{} (+{} more)", shown.join(", "), names.len() - limit)
    } else {
        shown.join(", ")
    }
}

/// Formats up to `max_names` names from `names` within `max_chars`, falling back to
/// `(+N more)` if even the first name does not fit, or `None` if nothing fits.
fn format_names_fitted(names: &[&str], max_names: usize, max_chars: usize) -> Option<String> {
    if names.is_empty() || max_chars == 0 {
        return None;
    }
    let mut shown = String::new();
    let mut count = 0usize;
    for name in names.iter().take(max_names) {
        let clean = escape_markdown(name);
        let sep = if count == 0 { "" } else { ", " };
        let remaining = names.len().saturating_sub(count + 1);
        let suffix_len = if remaining > 0 {
            format!(" (+{remaining} more)").chars().count()
        } else {
            0
        };
        let next_len = shown.chars().count() + sep.len() + clean.chars().count() + suffix_len;
        if next_len > max_chars {
            break;
        }
        shown.push_str(sep);
        shown.push_str(&clean);
        count += 1;
    }
    if count > 0 {
        let remaining = names.len().saturating_sub(count);
        if remaining > 0 {
            Some(format!("{shown} (+{remaining} more)"))
        } else {
            Some(shown)
        }
    } else {
        let summary = format!("(+{} more)", names.len());
        (summary.chars().count() <= max_chars).then_some(summary)
    }
}

/// Builds the poll body within `body_budget` characters, dynamically lowering the number of
/// displayed voter names per option before falling back to per-option char fitting or counts-only.
fn build_poll_body(
    option_rows: &[(String, Vec<&str>)],
    footer: &str,
    anonymous: bool,
    body_budget: usize,
) -> (String, bool) {
    let render_with_limit = |limit: usize| -> String {
        let mut lines = Vec::with_capacity(option_rows.len() * 2 + 2);
        for (line, voters) in option_rows {
            lines.push(line.clone());
            if !anonymous && !voters.is_empty() && limit > 0 {
                lines.push(format!("   ↳ {}", format_names(voters, limit)));
            }
        }
        lines.push(String::new());
        lines.push(footer.to_string());
        lines.join("\n")
    };

    if anonymous {
        return (render_with_limit(0), false);
    }

    // Pass 1: try decreasing displayed names per option evenly so all options stay balanced.
    for limit in (1..=MAX_NAMES_SHOWN).rev() {
        let candidate = render_with_limit(limit);
        if candidate.chars().count() <= body_budget {
            let truncated = option_rows.iter().any(|(_, v)| v.len() > limit);
            return (candidate, truncated);
        }
    }

    // Pass 2: fit voter lines into the exact remaining character budget (or omit them cleanly
    // when space is exhausted; counts remain visible on every option line).
    let counts_only = render_with_limit(0);
    let base_chars = counts_only.chars().count();
    let non_empty = option_rows.iter().filter(|(_, v)| !v.is_empty()).count();
    if non_empty == 0 || base_chars >= body_budget {
        return (counts_only, non_empty > 0);
    }
    let prefix_cost = "\n   ↳ ".chars().count();
    let per_opt_budget = (body_budget - base_chars) / non_empty;
    if per_opt_budget <= prefix_cost {
        return (counts_only, true);
    }
    let name_cap = per_opt_budget - prefix_cost;

    let mut lines = Vec::with_capacity(option_rows.len() * 2 + 2);
    for (line, voters) in option_rows {
        lines.push(line.clone());
        if let Some(fitted) = format_names_fitted(voters, MAX_NAMES_SHOWN, name_cap) {
            lines.push(format!("   ↳ {fitted}"));
        }
    }
    lines.push(String::new());
    lines.push(footer.to_string());
    let candidate = lines.join("\n");
    if candidate.chars().count() <= body_budget {
        (candidate, true)
    } else {
        (counts_only, true)
    }
}

/// Builds the RSVP body within `body_budget` characters, shrinking group name lists if needed.
fn build_rsvp_body(
    going_heading: &str,
    going: &[&str],
    maybe: &[&str],
    cant: &[&str],
    footer: &str,
    body_budget: usize,
) -> (String, bool) {
    let render = |limit: usize| -> String {
        format!(
            "{going_heading}\n{}\n\n\
             ❔ **Maybe** ({})\n{}\n\n\
             ❌ **Can't make it** ({})\n{}\n\n\
             {footer}",
            format_group_names(going, limit),
            maybe.len(),
            format_group_names(maybe, limit),
            cant.len(),
            format_group_names(cant, limit),
        )
    };
    let max_group = going.len().max(maybe.len()).max(cant.len());
    for limit in (0..=MAX_NAMES_SHOWN).rev() {
        let candidate = render(limit);
        if candidate.chars().count() <= body_budget {
            return (candidate, max_group > limit);
        }
    }
    (render(0), max_group > 0)
}

/// Final safety net guaranteeing `header + body <= MAX_V2_TEXT_CHARS` across all card types
/// while keeping `body` non-empty (`remaining >= 1`) and preserving `footer` when truncating.
fn clamp_v2_texts(header: &mut String, body: &mut String, footer: &str) {
    let h_len = header.chars().count();
    let b_len = body.chars().count();
    if h_len + b_len <= MAX_V2_TEXT_CHARS {
        return;
    }
    let max_header = (MAX_V2_TEXT_CHARS / 2).min(MAX_V2_TEXT_CHARS.saturating_sub(1));
    if h_len > max_header {
        *header = truncate_chars(header, max_header);
    }
    let remaining = MAX_V2_TEXT_CHARS
        .saturating_sub(header.chars().count())
        .max(1);
    if body.chars().count() > remaining {
        if !footer.is_empty()
            && let Some(prefix) = body.strip_suffix(footer)
        {
            let sep = if prefix.ends_with("\n\n") {
                "\n\n"
            } else if prefix.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let content_part = prefix.strip_suffix(sep).unwrap_or(prefix);
            let tail_len = sep.chars().count() + footer.chars().count();
            if remaining > tail_len {
                let content_budget = remaining - tail_len;
                *body = format!(
                    "{}{sep}{footer}",
                    truncate_chars(content_part, content_budget)
                );
            } else {
                *body = truncate_chars(footer, remaining);
            }
        } else {
            *body = truncate_chars(body, remaining);
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn format_group_names(names: &[&str], limit: usize) -> String {
    if names.is_empty() {
        "*None yet*".to_string()
    } else {
        format_names(names, limit)
    }
}

fn plural<'a>(n: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 { singular } else { plural }
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;

    use super::*;
    use crate::features::cards::store::{CardState, RSVP_OPTIONS};

    /// Verifies Discord's Components V2 message invariants:
    /// - No top-level `content` or `embeds`
    /// - `IS_COMPONENTS_V2` flag is set
    /// - Every `ActionRow` has 1..=5 components
    /// - Every `Button` label is 1..=80 chars and `custom_id` is 1..=100 chars
    /// - Total components in the message <= 40
    /// - Total text display chars <= 4000
    fn assert_v2_invariants(draft: &Draft) -> (usize, Vec<String>, Option<u32>, Vec<bool>) {
        assert!(
            draft.content.is_none(),
            "Components V2 messages must not set top-level content"
        );
        assert!(
            draft.embeds.is_none(),
            "Components V2 messages must not set top-level embeds"
        );
        let flags = draft.flags.expect("flags must be set");
        assert!(
            flags.contains(MessageFlags::IS_COMPONENTS_V2),
            "IS_COMPONENTS_V2 flag must be set"
        );

        let top = draft.components.as_ref().expect("components must be set");
        assert!(!top.is_empty());

        let mut total_components = 0usize;
        let mut texts = Vec::new();
        let mut accent = None;
        let mut button_disabled_flags = Vec::new();

        fn walk(
            components: &[Component],
            total: &mut usize,
            texts: &mut Vec<String>,
            accent: &mut Option<u32>,
            disabled_flags: &mut Vec<bool>,
        ) {
            for comp in components {
                *total += 1;
                match comp {
                    Component::Container(c) => {
                        *accent = c.accent_color.flatten();
                        walk(&c.components, total, texts, accent, disabled_flags);
                    }
                    Component::TextDisplay(t) => {
                        assert!(!t.content.is_empty());
                        texts.push(t.content.clone());
                    }
                    Component::ActionRow(row) => {
                        assert!(
                            (1..=5).contains(&row.components.len()),
                            "ActionRow has {} components (must be 1..=5)",
                            row.components.len()
                        );
                        walk(&row.components, total, texts, accent, disabled_flags);
                    }
                    Component::Button(b) => {
                        let label = b.label.as_deref().expect("button must have a label");
                        let len = label.chars().count();
                        assert!(
                            (1..=80).contains(&len),
                            "button label {label:?} length {len} outside 1..=80"
                        );
                        let cid = b.custom_id.as_deref().expect("button must have custom_id");
                        assert!(
                            (1..=100).contains(&cid.len()),
                            "custom_id {cid:?} length outside 1..=100"
                        );
                        disabled_flags.push(b.disabled);
                    }
                    _ => {}
                }
            }
        }

        walk(
            top,
            &mut total_components,
            &mut texts,
            &mut accent,
            &mut button_disabled_flags,
        );
        assert!(
            total_components <= 40,
            "V2 component count {total_components} exceeds Discord's limit of 40"
        );
        let total_chars: usize = texts.iter().map(|t| t.chars().count()).sum();
        assert!(
            total_chars <= 4000,
            "V2 text display total chars {total_chars} exceeds Discord's 4000 char limit"
        );
        (total_components, texts, accent, button_disabled_flags)
    }

    fn sample_poll(options: Vec<String>, anonymous: bool, closed: bool) -> CardView {
        CardView {
            card: Card {
                id: 7,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Poll,
                title: "Dinner tonight?".into(),
                description: Some("Vote before 7pm".into()),
                options,
                multi_select: false,
                anonymous,
                max_per_option: None,
                state: CardState::default(),
                closed,
                created_at: 100,
                closed_at: closed.then_some(200),
            },
            responses: vec![
                CardResponse {
                    option_idx: 0,
                    user_id: 10,
                    user_name: "Alice".into(),
                    updated_at: 101,
                },
                CardResponse {
                    option_idx: 0,
                    user_id: 11,
                    user_name: "Bob".into(),
                    updated_at: 102,
                },
                CardResponse {
                    option_idx: 1,
                    user_id: 12,
                    user_name: "Cara".into(),
                    updated_at: 103,
                },
            ],
        }
    }

    #[test]
    fn poll_card_invariants_progress_bars_and_anonymous_mode() {
        // 8 options with very long text (> 80 chars) to test truncation & row wrapping.
        let long_opts: Vec<String> = (1..=8)
            .map(|i| format!("Option {i} — {}", "super long choice label ".repeat(5)))
            .collect();
        let draft = render_card(&sample_poll(long_opts.clone(), false, false));
        let (_, texts, accent, disabled) = assert_v2_invariants(&draft);
        assert_eq!(accent, Some(ACCENT_POLL));
        assert_eq!(disabled.len(), 9); // 8 options + 1 close button
        assert!(disabled.iter().all(|&d| !d));

        let joined = texts.join("\n");
        assert!(joined.contains("`███████░░░` 67% (2)"));
        assert!(joined.contains("`███░░░░░░░` 33% (1)"));
        assert!(joined.contains("Alice, Bob"));

        // Verify poll option rows never exceed 4 buttons per row.
        let Component::Container(container) = &draft.components.as_ref().unwrap()[0] else {
            panic!("expected Container");
        };
        let row_sizes: Vec<usize> = container
            .components
            .iter()
            .filter_map(|c| match c {
                Component::ActionRow(row) => Some(row.components.len()),
                _ => None,
            })
            .collect();
        assert_eq!(row_sizes, vec![4, 4, 1]);

        // Anonymous mode omits voter names completely and adds `My vote` button.
        let anon_draft = render_card(&sample_poll(long_opts.clone(), true, false));
        let (_, anon_texts, _, anon_disabled) = assert_v2_invariants(&anon_draft);
        let anon_joined = anon_texts.join("\n");
        assert!(!anon_joined.contains("Alice"));
        assert!(!anon_joined.contains("Bob"));
        assert!(anon_joined.contains("Anonymous"));
        assert!(anon_joined.contains("by <@42>"));
        assert!(anon_joined.contains("Click again to remove vote"));
        assert_eq!(anon_disabled.len(), 10); // 8 options + My vote + Close

        // Closed poll swaps accent to gray, disables option buttons, flips Close -> Reopen (enabled),
        // and highlights winning option(s) with 🏆.
        let closed_draft = render_card(&sample_poll(long_opts, false, true));
        let (_, closed_texts, closed_accent, closed_disabled) = assert_v2_invariants(&closed_draft);
        assert_eq!(closed_accent, Some(ACCENT_CLOSED));
        assert!(closed_disabled[..8].iter().all(|&d| d));
        assert!(!closed_disabled[8], "Reopen button should be enabled");
        let closed_joined = closed_texts.join("\n");
        assert!(closed_joined.contains("🔒 Closed"));
        assert!(closed_joined.contains("1. 🏆 **Option 1"));
        assert!(!closed_joined.contains("2. 🏆"));
    }

    #[test]
    fn rsvp_card_invariants_and_capacity_banner() {
        let view = CardView {
            card: Card {
                id: 12,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Rsvp,
                title: "Raid night".into(),
                description: Some("Saturday 20:00".into()),
                options: RSVP_OPTIONS.iter().map(|s| (*s).to_string()).collect(),
                multi_select: false,
                anonymous: false,
                max_per_option: Some(2),
                state: CardState::default(),
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses: vec![
                CardResponse {
                    option_idx: 0,
                    user_id: 1,
                    user_name: "Cherry".into(),
                    updated_at: 101,
                },
                CardResponse {
                    option_idx: 0,
                    user_id: 2,
                    user_name: "Vivy".into(),
                    updated_at: 102,
                },
                CardResponse {
                    option_idx: 2,
                    user_id: 3,
                    user_name: "Bob".into(),
                    updated_at: 103,
                },
            ],
        };
        let draft = render_card(&view);
        let (_, texts, accent, disabled) = assert_v2_invariants(&draft);
        assert_eq!(accent, Some(ACCENT_RSVP));
        assert_eq!(disabled, vec![false, false, false, false]);
        let joined = texts.join("\n");
        assert!(joined.contains("Capacity: **2/2** Going *(Full)*"));
        assert!(joined.contains("✅ **Going** (2/2)"));
        assert!(joined.contains("Cherry, Vivy"));
        assert!(joined.contains("❔ **Maybe** (0)"));
        assert!(joined.contains("❌ **Can't make it** (1)"));
    }

    #[test]
    fn checklist_card_ten_items_and_closed_state() {
        let items: Vec<String> = (1..=10).map(|i| format!("Item {i}")).collect();
        let view = CardView {
            card: Card {
                id: 9,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Checklist,
                title: "Camping gear".into(),
                description: None,
                options: items,
                multi_select: false,
                anonymous: false,
                max_per_option: None,
                state: CardState::default(),
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses: vec![CardResponse {
                option_idx: 0,
                user_id: 1,
                user_name: "Cherry".into(),
                updated_at: 101,
            }],
        };

        let draft = render_card(&view);
        let (_, texts, accent, disabled) = assert_v2_invariants(&draft);
        assert_eq!(accent, Some(ACCENT_CHECKLIST));
        assert_eq!(disabled.len(), 11); // 10 items + 1 close button
        assert!(disabled.iter().all(|&d| !d));
        let joined = texts.join("\n");
        assert!(joined.contains("✅ **Item 1** — Cherry"));
        assert!(joined.contains("⬜ **Item 2** — *unclaimed*"));

        // Closed state disables the 10 checklist buttons, keeps Reopen enabled, and switches accent to gray.
        let mut closed_view = view;
        closed_view.card.closed = true;
        closed_view.card.closed_at = Some(200);
        let closed_draft = render_card(&closed_view);
        let (_, closed_texts, closed_accent, closed_disabled) = assert_v2_invariants(&closed_draft);
        assert_eq!(closed_accent, Some(ACCENT_CLOSED));
        assert!(closed_disabled[..10].iter().all(|&d| d));
        assert!(!closed_disabled[10], "Reopen button should be enabled");
        assert!(closed_texts.join("\n").contains("🔒 **Closed**"));
    }

    #[test]
    fn custom_id_parsing_round_trips_and_rejects_bad_input() {
        assert_eq!(option_button_id(42, 3), "cards:opt:42:3");
        assert_eq!(inc_button_id(42, 1), "cards:inc:42:1");
        assert_eq!(dec_button_id(42, 1), "cards:dec:42:1");
        assert_eq!(reset_button_id(42), "cards:reset:42");
        assert_eq!(prev_button_id(42), "cards:prev:42");
        assert_eq!(next_button_id(42), "cards:next:42");
        assert_eq!(reveal_button_id(42), "cards:rev:42");
        assert_eq!(close_button_id(42), "cards:close:42");
        assert_eq!(
            parse_action("opt:42:3"),
            Some(Action::Option {
                card_id: 42,
                idx: 3
            })
        );
        assert_eq!(
            parse_action("inc:42:1"),
            Some(Action::Increment {
                card_id: 42,
                idx: 1
            })
        );
        assert_eq!(
            parse_action("dec:42:1"),
            Some(Action::Decrement {
                card_id: 42,
                idx: 1
            })
        );
        assert_eq!(
            parse_action("reset:42"),
            Some(Action::Reset { card_id: 42 })
        );
        assert_eq!(
            parse_action("prev:42"),
            Some(Action::PrevPage { card_id: 42 })
        );
        assert_eq!(
            parse_action("next:42"),
            Some(Action::NextPage { card_id: 42 })
        );
        assert_eq!(
            parse_action("rev:42"),
            Some(Action::ToggleReveal { card_id: 42 })
        );
        assert_eq!(
            parse_action("close:42"),
            Some(Action::Close { card_id: 42 })
        );
        assert_eq!(
            parse_action("reopen:42"),
            Some(Action::Reopen { card_id: 42 })
        );
        assert_eq!(
            parse_action("myvote:42"),
            Some(Action::MyVote { card_id: 42 })
        );
        assert_eq!(
            parse_action("voters:42"),
            Some(Action::Voters { card_id: 42 })
        );
        assert_eq!(
            parse_action("reset_yes:42"),
            Some(Action::ResetConfirm { card_id: 42 })
        );
        assert_eq!(
            parse_action("reset_no:42"),
            Some(Action::ResetCancel { card_id: 42 })
        );
        assert_eq!(parse_action("opt:0:1"), None);
        assert_eq!(parse_action("opt:-1:1"), None);
        assert_eq!(parse_action("opt:42:abc"), None);
        assert_eq!(parse_action("close:0"), None);
        assert_eq!(parse_action("unknown:42"), None);
    }

    #[test]
    fn counter_reveal_and_teams_cards_meet_v2_invariants() {
        let counter = CardView {
            card: Card {
                id: 30,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Counter,
                title: "Raid Wipes".into(),
                description: Some("Tonight's scoreboard".into()),
                options: (1..=6).map(|i| format!("Boss {i}")).collect(),
                multi_select: false,
                anonymous: false,
                max_per_option: None,
                state: CardState {
                    counts: vec![5, 2, 0, 8, 1, 0],
                    last_actor: Some("Cherry".into()),
                    ..CardState::default()
                },
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses: Vec::new(),
        };
        let (_, c_texts, c_accent, c_disabled) = assert_v2_invariants(&render_card(&counter));
        assert_eq!(c_accent, Some(ACCENT_COUNTER));
        assert_eq!(c_disabled.len(), 14);
        assert!(c_texts.join("\n").contains("Last updated by Cherry"));

        let mut spoiler = CardView {
            card: Card {
                id: 31,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Reveal,
                title: "Trivia Question".into(),
                description: Some("Which planet has the most moons?".into()),
                options: vec!["Saturn!".into()],
                multi_select: false,
                anonymous: false,
                max_per_option: None,
                state: CardState::default(),
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses: Vec::new(),
        };
        let (_, s_hidden, s_accent, s_disabled) = assert_v2_invariants(&render_card(&spoiler));
        assert_eq!(s_accent, Some(ACCENT_REVEAL));
        assert_eq!(s_disabled.len(), 3); // Reveal + Peek + Close
        assert!(!s_hidden.join("\n").contains("Saturn!"));

        spoiler.card.state.revealed = true;
        let (_, s_shown, _, _) = assert_v2_invariants(&render_card(&spoiler));
        assert!(s_shown.join("\n").contains("Saturn!"));

        let paged = CardView {
            card: Card {
                id: 32,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Reveal,
                title: "Guide".into(),
                description: None,
                options: vec!["Page one".into(), "Page two".into(), "Page three".into()],
                multi_select: false,
                anonymous: false,
                max_per_option: None,
                state: CardState {
                    page: 1,
                    ..CardState::default()
                },
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses: Vec::new(),
        };
        let (_, p_texts, _, p_disabled) = assert_v2_invariants(&render_card(&paged));
        assert_eq!(p_disabled.len(), 3);
        let p_joined = p_texts.join("\n");
        assert!(p_joined.contains("Page 2 of 3"));
        assert!(p_joined.contains("Page two"));

        let teams = CardView {
            card: Card {
                id: 33,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Teams,
                title: "Raid Roles".into(),
                description: None,
                options: vec!["Tank".into(), "Healer".into(), "DPS".into()],
                multi_select: false,
                anonymous: false,
                max_per_option: Some(2),
                state: CardState::default(),
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses: vec![CardResponse {
                option_idx: 0,
                user_id: 1,
                user_name: "Cherry".into(),
                updated_at: 101,
            }],
        };
        let (_, t_texts, t_accent, t_disabled) = assert_v2_invariants(&render_card(&teams));
        assert_eq!(t_accent, Some(ACCENT_TEAMS));
        assert_eq!(t_disabled.len(), 4);
        let t_joined = t_texts.join("\n");
        assert!(t_joined.contains("**Tank** **(1/2)**"));
        assert!(t_joined.contains("Cherry"));
    }

    #[test]
    fn progress_bar_handles_zero_and_rounding() {
        assert_eq!(progress_bar(0, 0, 10), ("░░░░░░░░░░".into(), 0));
        assert_eq!(progress_bar(4, 6, 10), ("███████░░░".into(), 67));
        assert_eq!(progress_bar(6, 6, 10), ("██████████".into(), 100));
    }

    #[test]
    fn worst_case_poll_stays_under_v2_text_budget() {
        // Max title (200 chars) + max description (1000 chars) + 8 x 100-char options
        // + 12 x 32-char voters on EVERY option (96 total votes).
        let title = "T".repeat(200);
        let description = Some("D".repeat(1000));
        let options: Vec<String> = (1..=8)
            .map(|i| format!("O{i}-{}", "x".repeat(97)))
            .collect();
        let mut responses = Vec::with_capacity(8 * 12);
        for opt in 0..8 {
            for voter in 0..12 {
                responses.push(CardResponse {
                    option_idx: opt,
                    user_id: (opt * 100 + voter + 1) as u64,
                    user_name: format!("User{opt:02}_{voter:02}_{}", "n".repeat(22)),
                    updated_at: 100 + voter as i64,
                });
            }
        }
        let mut view = CardView {
            card: Card {
                id: 999,
                guild_id: Some(1),
                channel_id: 2,
                message_id: Some(3),
                creator_id: 42,
                kind: CardKind::Poll,
                title,
                description,
                options,
                multi_select: true,
                anonymous: false,
                max_per_option: None,
                state: CardState::default(),
                closed: false,
                created_at: 100,
                closed_at: None,
            },
            responses,
        };

        // Open worst-case poll fits strictly within MAX_V2_TEXT_CHARS (3900 <= 4000).
        let draft = render_card(&view);
        let (_, texts, _, _) = assert_v2_invariants(&draft);
        let total_chars: usize = texts.iter().map(|t| t.chars().count()).sum();
        assert!(
            total_chars <= MAX_V2_TEXT_CHARS,
            "open worst-case poll total_chars={total_chars} > {MAX_V2_TEXT_CHARS}"
        );
        let joined = texts.join("\n");
        assert!(
            joined.contains("(+"),
            "expected truncated voter overflow marker"
        );
        assert!(
            joined.contains("(12)"),
            "expected full vote counts preserved"
        );

        // Closing the worst-case poll must also stay <= MAX_V2_TEXT_CHARS.
        view.card.closed = true;
        view.card.closed_at = Some(200);
        let closed_draft = render_card(&view);
        let (_, closed_texts, _, _) = assert_v2_invariants(&closed_draft);
        let closed_total: usize = closed_texts.iter().map(|t| t.chars().count()).sum();
        assert!(
            closed_total <= MAX_V2_TEXT_CHARS,
            "closed worst-case poll total_chars={closed_total} > {MAX_V2_TEXT_CHARS}"
        );

        // Even pathological 200-char usernames on every option gracefully fall back within budget.
        for r in &mut view.responses {
            r.user_name = "W".repeat(200);
        }
        let extreme_draft = render_card(&view);
        let (_, extreme_texts, _, _) = assert_v2_invariants(&extreme_draft);
        let extreme_total: usize = extreme_texts.iter().map(|t| t.chars().count()).sum();
        assert!(
            extreme_total <= MAX_V2_TEXT_CHARS,
            "extreme worst-case poll total_chars={extreme_total} > {MAX_V2_TEXT_CHARS}"
        );
    }

    #[test]
    fn clamp_v2_texts_preserves_footer_and_stays_non_empty() {
        let footer = "🔒 **Closed** · *Card #42*";
        let mut header = "H".repeat(3000);
        let mut body = format!("{}\n\n{footer}", "B".repeat(3000));
        clamp_v2_texts(&mut header, &mut body, footer);

        assert!(header.chars().count() + body.chars().count() <= MAX_V2_TEXT_CHARS);
        assert!(!header.is_empty());
        assert!(!body.is_empty());
        assert!(
            body.ends_with(footer),
            "expected footer preserved at end of body, got: {body:?}"
        );
    }

    #[test]
    fn user_names_escape_markdown_characters() {
        let mut view = sample_poll(vec!["Pizza".into(), "Ramen".into()], false, false);
        view.responses[0].user_name = "**evil**_name_`code`[link](https://example.com)".into();
        let draft = render_card(&view);
        let (_, texts, _, _) = assert_v2_invariants(&draft);
        let joined = texts.join("\n");
        assert!(
            joined.contains(r"\*\*evil\*\*\_name\_\`code\`\[link\](https://example.com)"),
            "expected escaped markdown in rendered card, got:\n{joined}"
        );
    }

    #[test]
    fn truncated_poll_shows_voters_button_and_ephemeral_breakdowns() {
        let mut view = sample_poll(vec!["Pizza".into(), "Ramen".into()], false, false);
        view.responses = (0..15)
            .map(|i| CardResponse {
                option_idx: 0,
                user_id: i + 1,
                user_name: format!("Voter{i}"),
                updated_at: 100 + i as i64,
            })
            .collect();
        let draft = render_card(&view);
        let (_, _, _, disabled) = assert_v2_invariants(&draft);
        // 2 poll options + Voters + Close = 4 buttons
        assert_eq!(disabled.len(), 4);
        let json = serde_json::to_value(&draft).unwrap();
        let rows = json["components"][0]["components"].as_array().unwrap();
        let last_row = rows.last().unwrap()["components"].as_array().unwrap();
        assert_eq!(last_row[0]["label"].as_str(), Some("Voters"));

        let voters_draft = render_voters_ephemeral(&view);
        assert!(voters_draft.content.as_deref().unwrap().contains("Voter14"));

        let my_vote = render_my_vote_ephemeral(&view, 1);
        assert!(my_vote.content.as_deref().unwrap().contains("1. **Pizza**"));
        let no_vote = render_my_vote_ephemeral(&view, 999);
        assert!(
            no_vote
                .content
                .as_deref()
                .unwrap()
                .contains("haven't voted")
        );

        let reset_confirm = render_reset_confirm_ephemeral(&view.card);
        let rjson = serde_json::to_value(&reset_confirm).unwrap();
        let rlabels: Vec<&str> = rjson["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(rlabels, ["⚠️ Confirm Reset", "Cancel"]);
    }
}
