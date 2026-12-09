//! Pure Pachinko state, button IDs, score formatting, and Discord Components V2 cards.

use serde::Deserialize;
use twilight_model::channel::message::component::{ButtonStyle, Component};

use crate::features::games::{COLOR, escape};
use crate::util::discord::{
    Draft, button, buttons, emoji, v2_container, v2_media, v2_separator, v2_text,
};

/// Accent gold when a player hits the 10x JACKPOT pocket.
pub const JACKPOT_COLOR: u32 = 0xf5b414;

/// Default number of pachinko balls per drop.
pub const DEFAULT_BALLS: u8 = 3;

/// Launch lanes across the top of the pachinko cabinet (`0..=4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    FarLeft = 0,
    Left = 1,
    Center = 2,
    Right = 3,
    FarRight = 4,
}

impl Lane {
    pub const ALL: [Lane; 5] = [
        Lane::FarLeft,
        Lane::Left,
        Lane::Center,
        Lane::Right,
        Lane::FarRight,
    ];

    pub fn from_index(index: u8) -> Option<Lane> {
        match index {
            0 => Some(Lane::FarLeft),
            1 => Some(Lane::Left),
            2 => Some(Lane::Center),
            3 => Some(Lane::Right),
            4 => Some(Lane::FarRight),
            _ => None,
        }
    }

    pub fn index(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Lane::FarLeft => "Far Left",
            Lane::Left => "Left",
            Lane::Center => "Center",
            Lane::Right => "Right",
            Lane::FarRight => "Far Right",
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            Lane::FarLeft => "1️⃣",
            Lane::Left => "2️⃣",
            Lane::Center => "3️⃣",
            Lane::Right => "4️⃣",
            Lane::FarRight => "5️⃣",
        }
    }
}

/// Launch power presets controlling drop speed and horizontal spread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
    Soft,
    Medium,
    Full,
}

impl Power {
    pub fn as_str(self) -> &'static str {
        match self {
            Power::Soft => "soft",
            Power::Medium => "medium",
            Power::Full => "full",
        }
    }

    pub fn from_key(key: &str) -> Option<Power> {
        match key {
            "soft" => Some(Power::Soft),
            "medium" => Some(Power::Medium),
            "full" => Some(Power::Full),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Power::Soft => "Soft",
            Power::Medium => "Med",
            Power::Full => "Max",
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            Power::Soft => "🟢",
            Power::Medium => "🟡",
            Power::Full => "🔴",
        }
    }
}

/// Mutable state for one player's active pachinko machine.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: u32,
    pub owner_id: u64,
    pub owner_name: String,
    pub lane: Lane,
    pub power: Power,
    pub num_balls: u8,
    pub rounds_played: u32,
    pub session_points: u64,
    pub busy: bool,
}

impl Session {
    pub fn new(id: u32, owner_id: u64, owner_name: String, num_balls: u8) -> Self {
        Self {
            id,
            owner_id,
            owner_name,
            lane: Lane::Center,
            power: Power::Medium,
            num_balls: num_balls.clamp(1, 5),
            rounds_played: 0,
            session_points: 0,
            busy: false,
        }
    }
}

/// One ball's landing result from `scripts/mujoco_pachinko.py`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct BallResult {
    pub index: usize,
    pub pocket: usize,
    pub multiplier: u32,
    pub label: String,
    #[serde(default)]
    pub points: u64,
}

/// Structured result printed by `scripts/mujoco_pachinko.py` in `"mode": "drop"`.
#[derive(Debug, Clone, Deserialize)]
pub struct DropOutput {
    pub balls: Vec<BallResult>,
    pub total_points: u64,
}

impl DropOutput {
    pub fn hit_jackpot(&self) -> bool {
        self.balls.iter().any(|b| b.multiplier >= 10)
    }

    pub fn jackpot_count(&self) -> usize {
        self.balls.iter().filter(|b| b.multiplier >= 10).count()
    }
}

/// Button actions parsed from `games:pachinko:<id>:<verb>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Lane(Lane),
    Power(Power),
    Drop,
    Again,
    Quit,
}

/// Builds a button `custom_id` routed through `games:` -> `pachinko:`.
pub fn button_id(session_id: u32, verb: &str) -> String {
    format!("games:pachinko:{session_id}:{verb}")
}

/// Parses the suffix after `games:pachinko:`.
pub fn parse_button(action: &str) -> Option<(u32, Action)> {
    let (id_str, rest) = action.split_once(':')?;
    let id = id_str.parse::<u32>().ok()?;
    let parsed = match rest {
        "drop" => Action::Drop,
        "again" => Action::Again,
        "quit" => Action::Quit,
        _ if rest.starts_with("lane:") => {
            let idx = rest.strip_prefix("lane:")?.parse::<u8>().ok()?;
            Action::Lane(Lane::from_index(idx)?)
        }
        _ if rest.starts_with("power:") => {
            let key = rest.strip_prefix("power:")?;
            Action::Power(Power::from_key(key)?)
        }
        _ => return None,
    };
    Some((id, parsed))
}

/// Formats the pocket-by-pocket breakdown for a completed drop.
pub fn format_ball_breakdown(output: &DropOutput) -> String {
    let ball_icons = ["⚪", "🌸", "🔵", "🟡", "🟢"];
    output
        .balls
        .iter()
        .map(|b| {
            let icon = ball_icons[b.index % ball_icons.len()];
            let pts = if b.points > 0 {
                b.points
            } else {
                u64::from(b.multiplier) * 100
            };
            if b.multiplier >= 10 {
                format!(
                    "{icon} Ball {} → **🌟 {} (+{} pts)**",
                    b.index + 1,
                    b.label,
                    pts
                )
            } else if b.multiplier == 0 {
                format!("{icon} Ball {} → `0x` (+0 pts)", b.index + 1)
            } else {
                format!(
                    "{icon} Ball {} → **{}** (+{} pts)",
                    b.index + 1,
                    b.label,
                    pts
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds the 2 interactive control rows for the preview / aiming state.
fn control_rows(session: &Session, disabled: bool) -> [Component; 2] {
    let lane_row = buttons(Lane::ALL.into_iter().map(|lane| {
        let style = if lane == session.lane {
            ButtonStyle::Primary
        } else {
            ButtonStyle::Secondary
        };
        button(
            button_id(session.id, &format!("lane:{}", lane.index())),
            lane.label(),
            style,
        )
        .emoji(emoji(lane.emoji()))
        .disabled(disabled)
    }));

    let power_buttons = [Power::Soft, Power::Medium, Power::Full]
        .into_iter()
        .map(|power| {
            let style = if power == session.power {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            button(
                button_id(session.id, &format!("power:{}", power.as_str())),
                power.label(),
                style,
            )
            .emoji(emoji(power.emoji()))
            .disabled(disabled)
        });

    let action_row = buttons(
        power_buttons.chain([
            button(button_id(session.id, "drop"), "DROP!", ButtonStyle::Success)
                .emoji(emoji("🚀"))
                .disabled(disabled),
            button(button_id(session.id, "quit"), "Quit", ButtonStyle::Danger)
                .emoji(emoji("✖️"))
                .disabled(disabled),
        ]),
    );

    [lane_row, action_row]
}

/// Components V2 card for the interactive aiming preview.
pub fn preview_draft(session: &Session, preview_png: Vec<u8>) -> Draft {
    let player = escape(&session.owner_name);
    let session_line = if session.rounds_played > 0 {
        format!(
            "\nSession total: **{} pts** across {} {}",
            session.session_points,
            session.rounds_played,
            if session.rounds_played == 1 {
                "drop"
            } else {
                "drops"
            }
        )
    } else {
        String::new()
    };

    let header = format!(
        "## 🎰 3D Pachinko — {player}\nLane: **{} {}**  •  Power: **{} {}**  •  Balls: **{}**{session_line}",
        session.lane.emoji(),
        session.lane.label(),
        session.power.emoji(),
        session.power.label(),
        session.num_balls,
    );

    let [lane_row, action_row] = control_rows(session, false);
    let card = v2_container(
        Some(COLOR),
        vec![
            v2_text(header),
            v2_media(
                "pachinko_preview.png",
                Some(format!(
                    "3D Pachinko board aiming at {} ({} power)",
                    session.lane.label(),
                    session.power.label()
                )),
            ),
            v2_separator(),
            lane_row,
            action_row,
        ],
    );

    Draft::new()
        .v2()
        .remove_all_files()
        .file("pachinko_preview.png", preview_png)
        .components(vec![card])
}

/// Components V2 card shown briefly while the 3D physics drop is simulating.
pub fn simulating_draft(session: &Session) -> Draft {
    let player = escape(&session.owner_name);
    let [lane_row, action_row] = control_rows(session, true);
    let card = v2_container(
        Some(COLOR),
        vec![
            v2_text(format!(
                "## 🎰 3D Pachinko — {player}\n🚀 Dropping **{}** balls from **{} {}** at **{} {}** power… simulating 3D physics!",
                session.num_balls,
                session.lane.emoji(),
                session.lane.label(),
                session.power.emoji(),
                session.power.label(),
            )),
            v2_separator(),
            lane_row,
            action_row,
        ],
    );

    Draft::new().v2().components(vec![card])
}

/// Components V2 card showing the rendered MP4 replay, pocket breakdown, and Drop Again button.
pub fn result_draft(session: &Session, output: &DropOutput, mp4: Vec<u8>) -> Draft {
    let player = escape(&session.owner_name);
    let hit_jackpot = output.hit_jackpot();
    let accent = if hit_jackpot { JACKPOT_COLOR } else { COLOR };

    let title = if hit_jackpot {
        let count = output.jackpot_count();
        if count > 1 {
            format!("## 🌟 {count}x JACKPOT! — {player}")
        } else {
            format!("## 🌟 JACKPOT! — {player}")
        }
    } else {
        format!("## 🎰 3D Pachinko Results — {player}")
    };

    let breakdown = format_ball_breakdown(output);
    let summary = format!(
        "{title}\nLane: **{} {}**  •  Power: **{} {}**\n\n{breakdown}\n\n**Round Score:** **{} pts**  •  **Session Total:** **{} pts**",
        session.lane.emoji(),
        session.lane.label(),
        session.power.emoji(),
        session.power.label(),
        output.total_points,
        session.session_points,
    );

    let replay_row = buttons([
        button(
            button_id(session.id, "again"),
            "Drop Again",
            ButtonStyle::Primary,
        )
        .emoji(emoji("🎰")),
        button(
            button_id(session.id, "quit"),
            "Quit",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("✖️")),
    ]);

    let card = v2_container(
        Some(accent),
        vec![
            v2_text(summary),
            v2_media(
                "pachinko.mp4",
                Some(format!(
                    "3D Pachinko drop replay scoring {} points",
                    output.total_points
                )),
            ),
            v2_separator(),
            replay_row,
        ],
    );

    Draft::new()
        .v2()
        .remove_all_files()
        .file("pachinko.mp4", mp4)
        .components(vec![card])
}

/// Components V2 card when the player quits the machine.
pub fn closed_draft(session: &Session) -> Draft {
    let player = escape(&session.owner_name);
    let summary = if session.rounds_played > 0 {
        format!(
            "## 🎰 3D Pachinko — Session Ended\n{player} walked away with **{} pts** across **{}** {}.",
            session.session_points,
            session.rounds_played,
            if session.rounds_played == 1 {
                "drop"
            } else {
                "drops"
            }
        )
    } else {
        format!("## 🎰 3D Pachinko — Closed\n{player} stepped away from the machine.")
    };

    let card = v2_container(Some(COLOR), vec![v2_text(summary)]);
    Draft::new().v2().components(vec![card])
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;

    use super::*;

    #[test]
    fn button_ids_round_trip() {
        for lane in Lane::ALL {
            let id = button_id(42, &format!("lane:{}", lane.index()));
            let suffix = id.strip_prefix("games:pachinko:").unwrap();
            assert_eq!(parse_button(suffix), Some((42, Action::Lane(lane))));
        }

        for power in [Power::Soft, Power::Medium, Power::Full] {
            let id = button_id(7, &format!("power:{}", power.as_str()));
            let suffix = id.strip_prefix("games:pachinko:").unwrap();
            assert_eq!(parse_button(suffix), Some((7, Action::Power(power))));
        }

        assert_eq!(parse_button("99:drop"), Some((99, Action::Drop)));
        assert_eq!(parse_button("99:again"), Some((99, Action::Again)));
        assert_eq!(parse_button("99:quit"), Some((99, Action::Quit)));
        assert_eq!(parse_button("99:lane:9"), None);
        assert_eq!(parse_button("99:power:turbo"), None);
        assert_eq!(parse_button("bad:drop"), None);
    }

    #[test]
    fn score_breakdown_highlights_jackpot() {
        let out = DropOutput {
            balls: vec![
                BallResult {
                    index: 0,
                    pocket: 3,
                    multiplier: 10,
                    label: "10x JACKPOT".to_string(),
                    points: 1000,
                },
                BallResult {
                    index: 1,
                    pocket: 0,
                    multiplier: 0,
                    label: "0x".to_string(),
                    points: 0,
                },
                BallResult {
                    index: 2,
                    pocket: 2,
                    multiplier: 2,
                    label: "2x".to_string(),
                    points: 200,
                },
            ],
            total_points: 1200,
        };
        assert!(out.hit_jackpot());
        assert_eq!(out.jackpot_count(), 1);
        let text = format_ball_breakdown(&out);
        assert!(text.contains("10x JACKPOT"));
        assert!(text.contains("+1000 pts"));
        assert!(text.contains("`0x`"));
        assert!(text.contains("+200 pts"));
    }

    #[test]
    fn preview_draft_is_valid_components_v2_layout() {
        let mut session = Session::new(10, 1, "Cherry".to_string(), 3);
        session.lane = Lane::Right;
        session.power = Power::Full;

        let draft = preview_draft(&session, vec![1, 2, 3]);
        assert!(
            draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        assert!(draft.content.is_none());
        assert!(draft.embeds.is_none());
        assert_eq!(draft.files.len(), 1);
        assert_eq!(draft.files[0].filename, "pachinko_preview.png");

        let components = draft.components.as_ref().unwrap();
        assert_eq!(components.len(), 1);
        let Component::Container(container) = &components[0] else {
            panic!("expected V2 Container");
        };
        assert_eq!(container.components.len(), 5);
        assert!(matches!(container.components[0], Component::TextDisplay(_)));
        assert!(matches!(
            container.components[1],
            Component::MediaGallery(_)
        ));
        assert!(matches!(container.components[2], Component::Separator(_)));

        // Row 1: 5 lane buttons with Right highlighted Primary
        let Component::ActionRow(row1) = &container.components[3] else {
            panic!("expected lane ActionRow");
        };
        assert_eq!(row1.components.len(), 5);
        for (idx, comp) in row1.components.iter().enumerate() {
            let Component::Button(btn) = comp else {
                panic!("expected button");
            };
            let expected = if idx == Lane::Right.index() as usize {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            assert_eq!(btn.style, expected);
        }

        // Row 2: 3 power buttons + DROP! + Quit
        let Component::ActionRow(row2) = &container.components[4] else {
            panic!("expected power ActionRow");
        };
        assert_eq!(row2.components.len(), 5);
        let Component::Button(max_btn) = &row2.components[2] else {
            panic!("expected max button");
        };
        assert_eq!(max_btn.style, ButtonStyle::Primary);
        let Component::Button(drop_btn) = &row2.components[3] else {
            panic!("expected drop button");
        };
        assert_eq!(drop_btn.style, ButtonStyle::Success);
    }

    #[test]
    fn result_draft_uses_jackpot_accent_and_mp4_media() {
        let mut session = Session::new(5, 1, "Cherry".to_string(), 3);
        session.rounds_played = 1;
        session.session_points = 1000;
        let output = DropOutput {
            balls: vec![BallResult {
                index: 0,
                pocket: 3,
                multiplier: 10,
                label: "10x JACKPOT".to_string(),
                points: 1000,
            }],
            total_points: 1000,
        };

        let draft = result_draft(&session, &output, vec![0, 1, 2, 3]);
        assert!(
            draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        assert!(draft.content.is_none());
        assert!(draft.embeds.is_none());
        assert_eq!(draft.files.len(), 1);
        assert_eq!(draft.files[0].filename, "pachinko.mp4");

        let Component::Container(container) = &draft.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        assert_eq!(container.accent_color, Some(Some(JACKPOT_COLOR)));
    }
}
