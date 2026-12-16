//! The game's messages: the question with its buttons, the answer, and the final scores.
//! Everything here takes plain values and builds messages; nothing talks to Discord.

use twilight_model::channel::message::Embed;
use twilight_model::channel::message::component::{ButtonStyle, Component};
use twilight_util::builder::embed::{EmbedBuilder, EmbedFooterBuilder};

use super::game::{Outcome, Quote, Round};
use crate::features::games::{COLOR, escape, rank_badge};
use crate::util::discord::{Draft, button, buttons, emoji, no_pings};
use crate::util::shorten;

/// A button's ID: `games:who_said_it:pick:<game>:<round>:<person>`. `game` tells a running game
/// from an older one in the same channel.
pub fn button_id(game: u32, round: usize, person: u64) -> String {
    format!("games:who_said_it:pick:{game}:{round}:{person}")
}

/// Host/admin stop button ID for an active Who Said It game.
pub fn stop_button_id(game: u32) -> String {
    format!("games:who_said_it:stop:{game}")
}

/// Ephemeral confirmation button ID to confirm stopping an active Who Said It game.
pub fn stop_confirm_button_id(game: u32) -> String {
    format!("games:who_said_it:stop_ok:{game}")
}

/// Ephemeral cancel button ID for the stop confirmation prompt.
pub fn stop_cancel_button_id() -> &'static str {
    "games:who_said_it:stop_no"
}

/// Play Again button ID on the final scores embed.
pub fn replay_button_id() -> &'static str {
    "games:who_said_it:replay"
}

/// Parsed Who Said It component action (without the `games:who_said_it:` prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Pick {
        game: u32,
        round: usize,
        person: u64,
    },
    Stop(u32),
    StopConfirm(u32),
    StopCancel,
    Replay,
}

/// Reads what [`button_id`], [`stop_button_id`], or [`replay_button_id`] made, without the
/// `games:who_said_it:` prefix.
pub fn parse_action(action: &str) -> Option<Action> {
    if action == "replay" {
        return Some(Action::Replay);
    }
    if action == "stop_no" {
        return Some(Action::StopCancel);
    }
    if let Some(game_str) = action.strip_prefix("stop_ok:") {
        return Some(Action::StopConfirm(game_str.parse().ok()?));
    }
    if let Some(game_str) = action.strip_prefix("stop:") {
        return Some(Action::Stop(game_str.parse().ok()?));
    }
    let (game, round, person) = parse_button(action)?;
    Some(Action::Pick {
        game,
        round,
        person,
    })
}

/// Ephemeral 2-step confirmation shown when the host or an admin clicks `Stop`.
pub fn stop_confirm_card(game: u32) -> Draft {
    let row = buttons([
        button(
            stop_confirm_button_id(game),
            "Confirm Stop",
            ButtonStyle::Danger,
        )
        .emoji(emoji("⏹️")),
        button(
            stop_cancel_button_id(),
            "Keep Playing",
            ButtonStyle::Secondary,
        ),
    ]);
    Draft::new()
        .content("⏹️ **Stop this Who Said It? game early?**\n-# Scores from completed rounds will still be tallied.")
        .components(vec![row])
        .allowed_mentions(no_pings())
        .ephemeral()
}

/// Reads what [`button_id`] made, without the `games:who_said_it:` the dispatcher and the
/// games feature took off.
pub fn parse_button(action: &str) -> Option<(u32, usize, u64)> {
    let mut parts = action.strip_prefix("pick:")?.split(':');
    let game = parts.next()?.parse().ok()?;
    let round = parts.next()?.parse().ok()?;
    let person = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((game, round, person))
}

/// A question: the quote, when the answers close, and a 2×2 grid of choices plus a Stop button.
pub fn question(
    game: u32,
    index: usize,
    total: usize,
    round: &Round,
    ends_at: i64,
) -> (Embed, Vec<Component>) {
    let description = format!(
        "{}\n\nAnswers close <t:{ends_at}:R>.",
        quote_block(&round.quote.text)
    );
    let mut rows: Vec<Component> = round
        .choices
        .chunks(2)
        .map(|pair| {
            buttons(pair.iter().map(|person| {
                button(
                    button_id(game, index, person.id),
                    shorten(&person.name, 80),
                    ButtonStyle::Secondary,
                )
            }))
        })
        .collect();
    rows.push(buttons([button(
        stop_button_id(game),
        "Stop",
        ButtonStyle::Danger,
    )
    .emoji(emoji("⏹️"))]));
    (embed(index, total, round, description), rows)
}

/// The same question once it's over: the author's button turns green, every button stops
/// working, the text says who got it, and a 1-line `🏆 Top:` leader strip shows live standings.
pub fn answer(
    game: u32,
    index: usize,
    total: usize,
    round: &Round,
    outcome: &Outcome,
    standings: &[(String, u32)],
) -> (Embed, Vec<Component>) {
    let mut lines = vec![
        quote_block(&round.quote.text),
        String::new(),
        format!(
            "**It was {}.** [See the message]({})",
            escape(&round.author().name),
            round.quote.link
        ),
    ];
    if !outcome.right.is_empty() {
        let right: Vec<String> = outcome
            .right
            .iter()
            .map(|(name, points)| format!("{} +{points}", escape(name)))
            .collect();
        lines.push(format!("✅ {}", right.join(", ")));
    }
    if !outcome.wrong.is_empty() {
        let wrong: Vec<String> = outcome.wrong.iter().map(|name| escape(name)).collect();
        lines.push(format!("❌ {}", wrong.join(", ")));
    }
    if outcome.right.is_empty() && outcome.wrong.is_empty() {
        lines.push("Nobody answered.".to_string());
    }
    if !standings.is_empty() {
        let top: Vec<String> = standings
            .iter()
            .take(3)
            .enumerate()
            .map(|(i, (name, score))| format!("{}. {} ({score})", i + 1, escape(name)))
            .collect();
        lines.push(format!("-# 🏆 Top: {}", top.join(" · ")));
    }
    let rows: Vec<Component> = round
        .choices
        .chunks(2)
        .map(|pair| {
            buttons(pair.iter().map(|person| {
                let style = if person.id == round.quote.author {
                    ButtonStyle::Success
                } else {
                    ButtonStyle::Secondary
                };
                button(
                    button_id(game, index, person.id),
                    shorten(&person.name, 80),
                    style,
                )
                .disabled(true)
            }))
        })
        .collect();
    (embed(index, total, round, lines.join("\n")), rows)
}

/// The final scores, best first, with a `🔁 Play Again` button.
/// `early_note` explains if the game stopped early (unanswered or host-stopped).
pub fn scores(standings: &[(String, u32)], early_note: Option<&str>) -> (Embed, Vec<Component>) {
    let mut lines: Vec<String> = standings
        .iter()
        .take(15)
        .enumerate()
        .map(|(i, (name, score))| format!("{} **{}** {score}", rank_badge(i), escape(name)))
        .collect();
    if lines.is_empty() {
        lines.push("Nobody played this time.".to_string());
    }
    if let Some(note) = early_note {
        lines.push(String::new());
        lines.push(note.to_string());
    }
    let embed = EmbedBuilder::new()
        .title("Who said it? Final scores")
        .description(lines.join("\n"))
        .color(COLOR)
        .build();
    let replay = buttons([
        button(replay_button_id(), "Play Again", ButtonStyle::Primary).emoji(emoji("🔁")),
    ]);
    (embed, vec![replay])
}

fn embed(index: usize, total: usize, round: &Round, description: String) -> Embed {
    EmbedBuilder::new()
        .title(format!("Who said it? {}/{total}", index + 1))
        .description(description)
        .footer(EmbedFooterBuilder::new(said(&round.quote)))
        .color(COLOR)
        .build()
}

/// Where and when a quote was said: "Said in #general, March 2025", or "Said in March
/// 2025" for the channel the game is played in.
fn said(quote: &Quote) -> String {
    match &quote.place {
        Some(place) => format!("Said in #{place}, {}", quote.posted),
        None => format!("Said in {}", quote.posted),
    }
}

/// The quote as a Discord block quote, every line of it.
fn quote_block(text: &str) -> String {
    text.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_ids_read_back() {
        let id = button_id(7, 3, 123456789012345678);
        let action = id.strip_prefix("games:who_said_it:").unwrap();
        assert_eq!(parse_button(action), Some((7, 3, 123456789012345678)));
        assert_eq!(parse_button("pick:7:3"), None);
        assert_eq!(parse_button("pick:7:3:1:2"), None);
        assert_eq!(parse_button("other:7:3:1"), None);
    }

    #[test]
    fn another_channel_is_named_under_the_quote() {
        let mut quote = Quote {
            author: 1,
            text: "hi there everyone".into(),
            posted: "March 2025".into(),
            place: None,
            link: String::new(),
        };
        assert_eq!(said(&quote), "Said in March 2025");
        quote.place = Some("general".into());
        assert_eq!(said(&quote), "Said in #general, March 2025");
    }

    #[test]
    fn every_line_of_a_quote_is_quoted() {
        assert_eq!(quote_block("one\ntwo"), "> one\n> two");
    }

    #[test]
    fn question_uses_2x2_grid_plus_stop_and_scores_includes_play_again() {
        use super::super::game::Person;
        let round = Round::new(
            Quote {
                author: 1,
                text: "hello world".into(),
                posted: "March 2025".into(),
                place: None,
                link: "https://discord.com/channels/1/2/3".into(),
            },
            vec![
                Person {
                    id: 1,
                    name: "Alice".into(),
                },
                Person {
                    id: 2,
                    name: "Bob".into(),
                },
                Person {
                    id: 3,
                    name: "Charlie".into(),
                },
                Person {
                    id: 4,
                    name: "Dana".into(),
                },
            ],
        );
        let (_, rows) = question(7, 0, 5, &round, 1700);
        assert_eq!(rows.len(), 3);
        let j = serde_json::to_value(&rows).unwrap();
        assert_eq!(j[0]["components"].as_array().unwrap().len(), 2);
        assert_eq!(j[1]["components"].as_array().unwrap().len(), 2);
        assert_eq!(j[2]["components"][0]["label"], "Stop");

        let stop_id = stop_button_id(7);
        assert_eq!(
            parse_action(stop_id.strip_prefix("games:who_said_it:").unwrap()),
            Some(Action::Stop(7))
        );
        assert_eq!(parse_action("replay"), Some(Action::Replay));

        let (ans_embed, ans_rows) = answer(
            7,
            0,
            5,
            &round,
            &Outcome {
                right: vec![("Alice".into(), 180)],
                wrong: vec![],
            },
            &[("Alice".into(), 180), ("Bob".into(), 100)],
        );
        assert_eq!(ans_rows.len(), 2);
        assert!(
            ans_embed
                .description
                .unwrap()
                .contains("🏆 Top: 1. Alice (180) · 2. Bob (100)")
        );

        let (score_embed, score_rows) = scores(&[("Alice".into(), 180)], None);
        assert!(
            score_embed
                .description
                .unwrap()
                .contains("🥇 **Alice** 180")
        );
        let sj = serde_json::to_value(&score_rows).unwrap();
        assert_eq!(sj[0]["components"][0]["label"], "Play Again");
    }
}
