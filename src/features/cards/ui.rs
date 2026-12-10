//! Pure Discord Components V2 card renderers and custom ID helpers.
//!
//! Nothing here touches SQLite or Discord HTTP, so every layout and Discord limit
//! invariant can be checked directly in unit tests.

use std::collections::HashSet;

use twilight_model::channel::message::component::{ButtonStyle, Component};

use super::store::{Card, CardKind, CardResponse, CardView};
use crate::util::discord::{
    Draft, button, buttons, emoji, no_pings, v2_container, v2_separator, v2_text,
};

/// Blurple accent for an open poll card.
pub const ACCENT_POLL: u32 = 0x5865F2;
/// Emerald accent for an open RSVP card.
pub const ACCENT_RSVP: u32 = 0x3BA55C;
/// Amber accent for an open checklist card.
pub const ACCENT_CHECKLIST: u32 = 0xFAA61A;
/// Muted slate-gray accent once a card is closed.
pub const ACCENT_CLOSED: u32 = 0x6E7681;

const BAR_WIDTH: usize = 10;
const MAX_BUTTON_LABEL_CHARS: usize = 40;
const MAX_NAMES_SHOWN: usize = 12;

/// Parsed button action routed from `Cards::on_component`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Option { card_id: i64, idx: usize },
    Close { card_id: i64 },
}

/// Full `custom_id` for an option/RSVP/checklist button: `cards:opt:<card_id>:<idx>`.
pub fn option_button_id(card_id: i64, idx: usize) -> String {
    format!("cards:opt:{card_id}:{idx}")
}

/// Full `custom_id` for the close button: `cards:close:<card_id>`.
pub fn close_button_id(card_id: i64) -> String {
    format!("cards:close:{card_id}")
}

/// Parses the suffix after `cards:` into an [`Action`].
pub fn parse_action(action: &str) -> Option<Action> {
    if let Some(rest) = action.strip_prefix("opt:") {
        let (card_str, idx_str) = rest.split_once(':')?;
        let card_id = card_str.parse::<i64>().ok()?;
        let idx = idx_str.parse::<usize>().ok()?;
        return (card_id > 0).then_some(Action::Option { card_id, idx });
    }
    if let Some(card_str) = action.strip_prefix("close:") {
        let card_id = card_str.parse::<i64>().ok()?;
        return (card_id > 0).then_some(Action::Close { card_id });
    }
    None
}

/// Renders a poll, RSVP, or checklist card as a Discord Components V2 [`Draft`].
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
        }
    };

    let children = match card.kind {
        CardKind::Poll => build_poll_children(card, &view.responses),
        CardKind::Rsvp => build_rsvp_children(card, &view.responses),
        CardKind::Checklist => build_checklist_children(card, &view.responses),
    };

    Draft::new()
        .v2()
        .components(vec![v2_container(Some(accent), children)])
        .allowed_mentions(no_pings())
}

fn build_poll_children(card: &Card, responses: &[CardResponse]) -> Vec<Component> {
    let mut header = format!("## 📊 {}", sanitize_inline(&card.title));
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

    let mut body_lines = Vec::with_capacity(card.options.len() * 2 + 1);
    for (idx, option) in card.options.iter().enumerate() {
        let voters: Vec<&str> = responses
            .iter()
            .filter(|r| r.option_idx == idx)
            .map(|r| r.user_name.as_str())
            .collect();
        let (bar, pct) = progress_bar(voters.len(), total_votes, BAR_WIDTH);
        body_lines.push(format!(
            "{}. **{}** — `{bar}` {pct}% ({})",
            idx + 1,
            sanitize_inline(option),
            voters.len()
        ));
        if !card.anonymous && !voters.is_empty() {
            body_lines.push(format!("   ↳ {}", format_names(&voters, MAX_NAMES_SHOWN)));
        }
    }

    let vote_word = plural(total_votes, "vote", "votes");
    let voter_word = plural(unique_voters.len(), "voter", "voters");
    let footer = if card.closed {
        format!(
            "🔒 **Closed** · *Card #{} · Final tally: {total_votes} {vote_word} from {} {voter_word}*",
            card.id,
            unique_voters.len()
        )
    } else {
        format!(
            "*Card #{} · {total_votes} {vote_word} · {} {voter_word}*",
            card.id,
            unique_voters.len()
        )
    };
    body_lines.push(String::new());
    body_lines.push(footer);

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(body_lines.join("\n")),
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

    children.push(close_row(card));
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

    let mut header = format!("## 📅 {}", sanitize_inline(&card.title));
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
    let footer = if card.closed {
        format!(
            "🔒 **Closed** · *Card #{} · Final: {} going, {} maybe, {} can't make it*",
            card.id,
            going.len(),
            maybe.len(),
            cant.len()
        )
    } else {
        format!(
            "*Card #{} · {total} {}*",
            card.id,
            plural(total, "response", "responses")
        )
    };

    let body = format!(
        "{going_heading}\n{}\n\n\
         ❔ **Maybe** ({})\n{}\n\n\
         ❌ **Can't make it** ({})\n{}\n\n\
         {footer}",
        format_group_names(&going),
        maybe.len(),
        format_group_names(&maybe),
        cant.len(),
        format_group_names(&cant),
    );

    let rsvp_row = buttons([
        button(
            option_button_id(card.id, 0),
            "Going",
            if card.closed {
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

    vec![
        v2_text(header),
        v2_separator(),
        v2_text(body),
        v2_separator(),
        rsvp_row,
        close_row(card),
    ]
}

fn build_checklist_children(card: &Card, responses: &[CardResponse]) -> Vec<Component> {
    let claimed_count = (0..card.options.len())
        .filter(|&idx| responses.iter().any(|r| r.option_idx == idx))
        .count();

    let mut header = format!("## 📋 {}", sanitize_inline(&card.title));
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
        let item_clean = sanitize_inline(item);
        match claimant {
            Some(resp) => {
                lines.push(format!(
                    "{}. ✅ **{item_clean}** — {}",
                    idx + 1,
                    sanitize_inline(&resp.user_name)
                ));
            }
            None => {
                lines.push(format!("{}. ⬜ **{item_clean}** — *unclaimed*", idx + 1));
            }
        }
    }

    let footer = if card.closed {
        format!(
            "🔒 **Closed** · *Card #{} · Final: {claimed_count}/{} claimed*",
            card.id,
            card.options.len()
        )
    } else {
        format!("*Card #{} · Click an item to claim or unclaim it*", card.id)
    };
    lines.push(String::new());
    lines.push(footer);

    let mut children = vec![
        v2_text(header),
        v2_separator(),
        v2_text(lines.join("\n")),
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

fn close_row(card: &Card) -> Component {
    let label = if card.closed { "Closed" } else { "Close" };
    buttons([
        button(close_button_id(card.id), label, ButtonStyle::Secondary)
            .emoji(emoji("🔒"))
            .disabled(card.closed),
    ])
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

fn sanitize_inline(text: &str) -> String {
    text.replace(['\n', '\r'], " ").trim().to_string()
}

fn format_names(names: &[&str], limit: usize) -> String {
    let shown: Vec<String> = names
        .iter()
        .take(limit)
        .map(|n| sanitize_inline(n))
        .collect();
    if names.len() > limit {
        format!("{} (+{} more)", shown.join(", "), names.len() - limit)
    } else {
        shown.join(", ")
    }
}

fn format_group_names(names: &[&str]) -> String {
    if names.is_empty() {
        "*None yet*".to_string()
    } else {
        format_names(names, MAX_NAMES_SHOWN)
    }
}

fn plural<'a>(n: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 { singular } else { plural }
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;

    use super::*;
    use crate::features::cards::store::RSVP_OPTIONS;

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

        // Anonymous mode omits voter names completely.
        let anon_draft = render_card(&sample_poll(long_opts.clone(), true, false));
        let (_, anon_texts, _, _) = assert_v2_invariants(&anon_draft);
        let anon_joined = anon_texts.join("\n");
        assert!(!anon_joined.contains("Alice"));
        assert!(!anon_joined.contains("Bob"));
        assert!(anon_joined.contains("Anonymous"));

        // Closed poll swaps accent to gray, disables all buttons, shows Closed banner.
        let closed_draft = render_card(&sample_poll(long_opts, false, true));
        let (_, closed_texts, closed_accent, closed_disabled) = assert_v2_invariants(&closed_draft);
        assert_eq!(closed_accent, Some(ACCENT_CLOSED));
        assert!(closed_disabled.iter().all(|&d| d));
        assert!(closed_texts.join("\n").contains("🔒 Closed"));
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

        // Closed state disables all 11 buttons and switches accent to gray.
        let mut closed_view = view;
        closed_view.card.closed = true;
        closed_view.card.closed_at = Some(200);
        let closed_draft = render_card(&closed_view);
        let (_, closed_texts, closed_accent, closed_disabled) = assert_v2_invariants(&closed_draft);
        assert_eq!(closed_accent, Some(ACCENT_CLOSED));
        assert!(closed_disabled.iter().all(|&d| d));
        assert!(closed_texts.join("\n").contains("🔒 **Closed**"));
    }

    #[test]
    fn custom_id_parsing_round_trips_and_rejects_bad_input() {
        assert_eq!(option_button_id(42, 3), "cards:opt:42:3");
        assert_eq!(close_button_id(42), "cards:close:42");
        assert_eq!(
            parse_action("opt:42:3"),
            Some(Action::Option {
                card_id: 42,
                idx: 3
            })
        );
        assert_eq!(
            parse_action("close:42"),
            Some(Action::Close { card_id: 42 })
        );
        assert_eq!(parse_action("opt:0:1"), None);
        assert_eq!(parse_action("opt:-1:1"), None);
        assert_eq!(parse_action("opt:42:abc"), None);
        assert_eq!(parse_action("close:0"), None);
        assert_eq!(parse_action("unknown:42"), None);
    }

    #[test]
    fn progress_bar_handles_zero_and_rounding() {
        assert_eq!(progress_bar(0, 0, 10), ("░░░░░░░░░░".into(), 0));
        assert_eq!(progress_bar(4, 6, 10), ("███████░░░".into(), 67));
        assert_eq!(progress_bar(6, 6, 10), ("██████████".into(), 100));
    }
}
