//! Universal Discord Draft & Components V2 constraint validator.
//!
//! Asserts Discord's real API ceilings on any serialized `Draft`:
//! - Plain message content <= 2,000 chars.
//! - Components V2 (`flags & (1 << 15) != 0`): no `content`/`embeds`, <= 40 total components,
//!   total `TextDisplay` (type 10) chars <= 4,000, and every `TextDisplay` is non-empty.
//! - ActionRow (type 1): <= 5 buttons, or 1 select menu with 1..=25 options.
//! - All `custom_id`s: 1..=100 chars and unique within the message.
//! - Button labels <= 80 chars; select option labels/values/descriptions <= 100 chars.
//! - Component Unicode emojis must be Discord-valid emojis (rejects non-emoji arrows like `"←"`
//!   and bare text-presentation symbols missing VS16 that trigger Discord HTTP 50035).

use std::collections::HashSet;

use serde_json::Value;
use vivy::util::discord::Draft;

const IS_COMPONENTS_V2: u64 = 1 << 15;

pub fn assert_valid_discord_draft(draft: &Draft, label: &str) {
    let val = serde_json::to_value(draft).expect("Draft must serialize to JSON");
    let flags = val.get("flags").and_then(Value::as_u64).unwrap_or(0);
    let is_v2 = (flags & IS_COMPONENTS_V2) != 0;

    if is_v2 {
        assert!(
            val.get("content")
                .is_none_or(|c| c.is_null() || c.as_str() == Some("")),
            "[{label}] V2 message must not set `content`"
        );
        assert!(
            val.get("embeds")
                .is_none_or(|e| e.is_null() || e.as_array().is_some_and(Vec::is_empty)),
            "[{label}] V2 message must not set `embeds`"
        );
    } else if let Some(content) = val.get("content").and_then(Value::as_str) {
        let len = content.chars().count();
        assert!(
            len <= 2000,
            "[{label}] plain content exceeds Discord 2,000-char limit ({len} chars)"
        );
    }

    let mut total_components = 0usize;
    let mut total_v2_text_chars = 0usize;
    let mut custom_ids = HashSet::new();

    if let Some(components) = val.get("components").and_then(Value::as_array) {
        for comp in components {
            walk_component(
                comp,
                label,
                &mut total_components,
                &mut total_v2_text_chars,
                &mut custom_ids,
            );
        }
    }

    if is_v2 {
        assert!(
            total_components <= 40,
            "[{label}] V2 message exceeds 40 total components ({total_components})"
        );
        assert!(
            total_v2_text_chars <= 4000,
            "[{label}] V2 TextDisplay sum exceeds 4,000 chars ({total_v2_text_chars})"
        );
    }
}

fn walk_component(
    comp: &Value,
    label: &str,
    total_components: &mut usize,
    total_v2_text_chars: &mut usize,
    custom_ids: &mut HashSet<String>,
) {
    *total_components += 1;
    let kind = comp.get("type").and_then(Value::as_u64).unwrap_or(0);

    if let Some(cid) = comp.get("custom_id").and_then(Value::as_str) {
        assert!(
            !cid.is_empty() && cid.len() <= 100,
            "[{label}] custom_id length out of bounds (1..=100): {cid:?}"
        );
        assert!(
            custom_ids.insert(cid.to_string()),
            "[{label}] duplicate custom_id in single message: {cid:?}"
        );
    }

    match kind {
        // ActionRow
        1 => {
            if let Some(children) = comp.get("components").and_then(Value::as_array) {
                assert!(
                    !children.is_empty() && children.len() <= 5,
                    "[{label}] ActionRow must have 1..=5 children (got {})",
                    children.len()
                );
                for child in children {
                    walk_component(
                        child,
                        label,
                        total_components,
                        total_v2_text_chars,
                        custom_ids,
                    );
                }
            }
        }
        // Button
        2 => {
            if let Some(lbl) = comp.get("label").and_then(Value::as_str) {
                let len = lbl.chars().count();
                assert!(
                    len <= 80,
                    "[{label}] button label exceeds 80 chars ({len}): {lbl:?}"
                );
            }
            if let Some(em) = comp.get("emoji") {
                validate_component_emoji(em, label);
            }
        }
        // StringSelect
        3 => {
            if let Some(options) = comp.get("options").and_then(Value::as_array) {
                assert!(
                    !options.is_empty() && options.len() <= 25,
                    "[{label}] select menu options out of bounds (1..=25, got {})",
                    options.len()
                );
                let mut values = HashSet::new();
                for opt in options {
                    let lbl = opt.get("label").and_then(Value::as_str).unwrap_or("");
                    assert!(
                        !lbl.is_empty() && lbl.chars().count() <= 100,
                        "[{label}] select option label out of bounds: {lbl:?}"
                    );
                    let val = opt.get("value").and_then(Value::as_str).unwrap_or("");
                    assert!(
                        !val.is_empty() && val.chars().count() <= 100,
                        "[{label}] select option value out of bounds: {val:?}"
                    );
                    assert!(
                        values.insert(val.to_string()),
                        "[{label}] duplicate select option value: {val:?}"
                    );
                    if let Some(desc) = opt.get("description").and_then(Value::as_str) {
                        assert!(
                            desc.chars().count() <= 100,
                            "[{label}] select option description exceeds 100 chars: {desc:?}"
                        );
                    }
                    if let Some(em) = opt.get("emoji") {
                        validate_component_emoji(em, label);
                    }
                }
            }
        }
        // Section (type 9): components + optional accessory
        9 => {
            if let Some(children) = comp.get("components").and_then(Value::as_array) {
                for child in children {
                    walk_component(
                        child,
                        label,
                        total_components,
                        total_v2_text_chars,
                        custom_ids,
                    );
                }
            }
            if let Some(acc) = comp.get("accessory")
                && !acc.is_null()
            {
                walk_component(
                    acc,
                    label,
                    total_components,
                    total_v2_text_chars,
                    custom_ids,
                );
            }
        }
        // TextDisplay (type 10)
        10 => {
            let text = comp.get("content").and_then(Value::as_str).unwrap_or("");
            assert!(
                !text.is_empty(),
                "[{label}] TextDisplay content must not be empty"
            );
            *total_v2_text_chars += text.chars().count();
        }
        // Container (type 17)
        17 => {
            if let Some(children) = comp.get("components").and_then(Value::as_array) {
                for child in children {
                    walk_component(
                        child,
                        label,
                        total_components,
                        total_v2_text_chars,
                        custom_ids,
                    );
                }
            }
        }
        _ => {}
    }
}

/// Validates a component `emoji` object against Discord's strict `50035` component emoji rules.
/// Rejects non-emoji Unicode arrows (like `"←"`, `"→"`) and bare text-presentation symbols
/// (like `"🗑"`, `"▶"`, `"⏸"`, `"↩"`, `"🏷"`, `"⚙"`) that lack U+FE0F.
fn validate_component_emoji(em: &Value, label: &str) {
    if em.is_null() {
        return;
    }
    // Custom guild emoji has a non-null `id`.
    if em.get("id").is_some_and(|id| !id.is_null()) {
        return;
    }
    let Some(name) = em.get("name").and_then(Value::as_str) else {
        panic!("[{label}] Unicode component emoji missing `name`: {em}");
    };
    assert!(
        !name.is_empty(),
        "[{label}] Unicode component emoji has empty `name`"
    );
    // Reject plain Unicode arrows U+2190..=U+2193 (`←`, `↑`, `→`, `↓`) which Discord rejects with 50035.
    const NON_EMOJI_ARROWS: &[&str] = &["←", "→", "↑", "↓", "⇐", "⇒", "⇑", "⇓", "•", "·", "—", "–"];
    assert!(
        !NON_EMOJI_ARROWS.contains(&name),
        "[{label}] non-Discord component emoji {name:?} triggers HTTP 50035; use a real emoji like ⬅️/➡️"
    );
    // Reject bare text-default Unicode codepoints that Discord rejects unless paired with U+FE0F.
    const NEEDS_VS16: &[&str] = &[
        "🗑", "🏷", "▶", "⏸", "⏹", "↩", "↪", "⚙", "✏", "✂", "ℹ", "⚠", "♻", "☀", "☁", "❤", "✈", "✉",
        "◀", "⏮", "⏭", "⏯", "✖",
    ];
    assert!(
        !NEEDS_VS16.contains(&name),
        "[{label}] component emoji {name:?} is missing U+FE0F variation selector (use emoji presentation)"
    );
    assert!(
        !name.is_ascii(),
        "[{label}] plain ASCII string {name:?} is not a valid Discord Unicode emoji"
    );
}
