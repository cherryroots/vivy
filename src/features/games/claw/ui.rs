//! Pure state machine, grid clamping, button IDs, and Discord Components V2 builders
//! for the 3D Arcade Claw Machine (`/games claw`).

use serde::Deserialize;
use serde_json::Value;
use twilight_model::channel::message::component::ButtonStyle;

use crate::util::discord::{
    Draft, button, buttons, emoji, v2_container, v2_media, v2_separator, v2_text,
};

/// Filename attached for aiming preview snapshots.
pub const PREVIEW_FILENAME: &str = "claw_preview.png";
/// Filename attached for the physics drop replay video.
pub const VIDEO_FILENAME: &str = "claw_play.mp4";

/// Inclusive integer grid bounds for D-pad aiming (`-4..=4` => 9x9 grid).
pub const GRID_MIN: i8 = -4;
pub const GRID_MAX: i8 = 4;

/// Accent colors for the Components V2 card border.
const ACCENT_AIMING: u32 = 0x00e8ff;
const ACCENT_DROPPING: u32 = 0xff3e9a;
const ACCENT_WIN: u32 = 0x48f594;
const ACCENT_NEAR_MISS: u32 = 0xffb830;
const ACCENT_MISS: u32 = 0x8b7ea8;

/// A prize won from the claw machine.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WonPrize {
    pub id: usize,
    pub name: String,
    pub emoji: String,
    pub rarity: String,
}

/// Result of a `"mode": "drop"` physics run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropOutcome {
    pub won: Vec<WonPrize>,
    pub near_miss: bool,
}

/// Lifecycle phase of a claw machine session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Aiming,
    Dropping,
    Finished(DropOutcome),
    Closed,
}

/// A directional nudge on the D-pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Up,
    Down,
    Right,
}

/// Button actions handled by `on_component`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Move(Direction),
    Drop,
    Reset,
    PlayAgain,
    Quit,
}

/// State of an active claw machine session in a channel.
#[derive(Debug, Clone)]
pub struct Machine {
    pub id: u32,
    pub player_id: u64,
    pub player_name: String,
    pub seed: u32,
    pub grid_x: i8,
    pub grid_y: i8,
    pub phase: Phase,
    /// Serialized prize poses returned by `scripts/mujoco_claw.py` so nudges and drops
    /// share the exact same settled prize pile.
    pub prizes: Option<Value>,
}

impl Machine {
    pub fn new(id: u32, player_id: u64, player_name: String, seed: u32) -> Self {
        Self {
            id,
            player_id,
            player_name,
            seed,
            grid_x: 0,
            grid_y: 0,
            phase: Phase::Aiming,
            prizes: None,
        }
    }

    /// Normalized `claw_x` in `[-1.0, 1.0]` for `scripts/mujoco_claw.py`.
    pub fn claw_x(&self) -> f64 {
        f64::from(self.grid_x) / f64::from(GRID_MAX)
    }

    /// Normalized `claw_y` in `[-1.0, 1.0]` for `scripts/mujoco_claw.py`.
    pub fn claw_y(&self) -> f64 {
        f64::from(self.grid_y) / f64::from(GRID_MAX)
    }

    /// Nudges the claw by one grid step while `Aiming`, clamping to `[GRID_MIN, GRID_MAX]`.
    /// Returns `true` if the coordinates actually changed.
    pub fn nudge(&mut self, dir: Direction) -> bool {
        if self.phase != Phase::Aiming {
            return false;
        }
        let (dx, dy) = match dir {
            Direction::Left => (-1, 0),
            Direction::Right => (1, 0),
            Direction::Up => (0, 1),
            Direction::Down => (0, -1),
        };
        let next_x = (self.grid_x + dx).clamp(GRID_MIN, GRID_MAX);
        let next_y = (self.grid_y + dy).clamp(GRID_MIN, GRID_MAX);
        let changed = next_x != self.grid_x || next_y != self.grid_y;
        self.grid_x = next_x;
        self.grid_y = next_y;
        changed
    }

    /// Transitions `Aiming -> Dropping`. Returns `false` if not currently aiming.
    pub fn begin_drop(&mut self) -> bool {
        if self.phase != Phase::Aiming {
            return false;
        }
        self.phase = Phase::Dropping;
        true
    }

    /// Transitions `Dropping -> Finished(outcome)`.
    pub fn finish_drop(&mut self, outcome: DropOutcome) {
        self.phase = Phase::Finished(outcome);
    }

    /// Resets the machine with a fresh seed and centered claw.
    pub fn reset(&mut self, new_seed: u32) {
        self.seed = new_seed;
        self.grid_x = 0;
        self.grid_y = 0;
        self.phase = Phase::Aiming;
        self.prizes = None;
    }

    /// Marks the session closed.
    pub fn close(&mut self) {
        self.phase = Phase::Closed;
    }

    /// Number of prizes currently tracked in `prizes` JSON, if settled.
    pub fn prize_count(&self) -> usize {
        self.prizes
            .as_ref()
            .and_then(Value::as_array)
            .map_or(11, Vec::len)
    }
}

/// Formats a button custom ID: `games:claw:<game_id>:<verb>`.
pub fn button_id(game_id: u32, action: Action) -> String {
    let verb = match action {
        Action::Move(Direction::Left) => "left",
        Action::Move(Direction::Up) => "up",
        Action::Move(Direction::Down) => "down",
        Action::Move(Direction::Right) => "right",
        Action::Drop => "drop",
        Action::Reset => "reset",
        Action::PlayAgain => "again",
        Action::Quit => "quit",
    };
    format!("games:claw:{game_id}:{verb}")
}

/// Parses the suffix after `games:claw:` into `(game_id, Action)`.
pub fn parse_button(suffix: &str) -> Option<(u32, Action)> {
    let (id_str, verb) = suffix.split_once(':')?;
    let game_id = id_str.parse::<u32>().ok()?;
    let action = match verb {
        "left" => Action::Move(Direction::Left),
        "up" => Action::Move(Direction::Up),
        "down" => Action::Move(Direction::Down),
        "right" => Action::Move(Direction::Right),
        "drop" => Action::Drop,
        "reset" => Action::Reset,
        "again" => Action::PlayAgain,
        "quit" => Action::Quit,
        _ => return None,
    };
    Some((game_id, action))
}

/// Builds the Components V2 card for live D-pad aiming.
pub fn aiming_draft(machine: &Machine, preview_png: Option<Vec<u8>>) -> Draft {
    let player = crate::features::games::escape(&machine.player_name);
    let header = format!(
        "### 🕹️ 3D Arcade Claw Machine — {player}\n\
         Aim the laser over a prize (`X: {:+}`, `Y: {:+}` • **{} prizes** in cabinet), then press **🎯 DROP CLAW!**",
        machine.grid_x,
        machine.grid_y,
        machine.prize_count(),
    );

    let row1 = buttons([
        button(
            button_id(machine.id, Action::Move(Direction::Left)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬅️"))
        .disabled(machine.grid_x <= GRID_MIN),
        button(
            button_id(machine.id, Action::Move(Direction::Up)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬆️"))
        .disabled(machine.grid_y >= GRID_MAX),
        button(
            button_id(machine.id, Action::Move(Direction::Down)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬇️"))
        .disabled(machine.grid_y <= GRID_MIN),
        button(
            button_id(machine.id, Action::Move(Direction::Right)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("➡️"))
        .disabled(machine.grid_x >= GRID_MAX),
        button(
            button_id(machine.id, Action::Drop),
            "DROP CLAW!",
            ButtonStyle::Success,
        )
        .emoji(emoji("🎯")),
    ]);

    let row2 = buttons([
        button(
            button_id(machine.id, Action::Reset),
            "New Machine",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
        button(
            button_id(machine.id, Action::Quit),
            "Quit",
            ButtonStyle::Danger,
        )
        .emoji(emoji("✖️")),
    ]);

    let card = v2_container(
        Some(ACCENT_AIMING),
        vec![
            v2_text(header),
            v2_media(
                PREVIEW_FILENAME,
                Some("Live 3D claw machine preview".to_string()),
            ),
            v2_separator(),
            row1,
            row2,
        ],
    );

    let mut draft = Draft::new().v2().components(vec![card]);
    if let Some(png) = preview_png {
        draft = draft.remove_all_files().file(PREVIEW_FILENAME, png);
    }
    draft
}

/// Builds the Components V2 card shown while the claw drop physics simulation is running.
pub fn grabbing_draft(machine: &Machine) -> Draft {
    let player = crate::features::games::escape(&machine.player_name);
    let header = format!(
        "### 🕹️ 3D Arcade Claw Machine — {player}\n\
         ⏳ **Grabbing…** Lowering the 3-prong claw at `({:+}, {:+})` and simulating physics!",
        machine.grid_x, machine.grid_y,
    );

    let row1 = buttons([
        button(
            button_id(machine.id, Action::Move(Direction::Left)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬅️"))
        .disabled(true),
        button(
            button_id(machine.id, Action::Move(Direction::Up)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬆️"))
        .disabled(true),
        button(
            button_id(machine.id, Action::Move(Direction::Down)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬇️"))
        .disabled(true),
        button(
            button_id(machine.id, Action::Move(Direction::Right)),
            "",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("➡️"))
        .disabled(true),
        button(
            button_id(machine.id, Action::Drop),
            "Grabbing…",
            ButtonStyle::Success,
        )
        .emoji(emoji("🎯"))
        .disabled(true),
    ]);

    let card = v2_container(
        Some(ACCENT_DROPPING),
        vec![
            v2_text(header),
            v2_media(PREVIEW_FILENAME, Some("Claw locked on target".to_string())),
            v2_separator(),
            row1,
        ],
    );

    Draft::new().v2().components(vec![card])
}

/// Builds the Components V2 result card with the rendered MP4 replay and Play Again button.
pub fn result_draft(machine: &Machine, outcome: &DropOutcome, video_mp4: Vec<u8>) -> Draft {
    let player = crate::features::games::escape(&machine.player_name);
    let (accent, commentary) = if !outcome.won.is_empty() {
        let prize_lines = outcome
            .won
            .iter()
            .map(|p| format!("{} **{}** (`{}`)", p.emoji, p.name, p.rarity))
            .collect::<Vec<_>>()
            .join(", ");
        (
            ACCENT_WIN,
            format!("🎉 **PRIZE WON!** {player} snagged {prize_lines} straight into the chute!"),
        )
    } else if outcome.near_miss {
        (
            ACCENT_NEAR_MISS,
            format!(
                "😱 **SO CLOSE!** {player} had a prize in the prongs, but it slipped mid-air! Classic arcade heartbreak."
            ),
        )
    } else {
        (
            ACCENT_MISS,
            format!(
                "💨 **Empty grab!** The claw came up empty for {player}. Nudge closer to a prize and try again!"
            ),
        )
    };

    let header = format!("### 🕹️ 3D Arcade Claw Machine — {player}\n{commentary}");

    let row = buttons([
        button(
            button_id(machine.id, Action::PlayAgain),
            "Play Again",
            ButtonStyle::Primary,
        )
        .emoji(emoji("🕹️")),
        button(
            button_id(machine.id, Action::Quit),
            "Quit",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("✖️")),
    ]);

    let card = v2_container(
        Some(accent),
        vec![
            v2_text(header),
            v2_media(
                VIDEO_FILENAME,
                Some("3D MuJoCo claw machine drop replay".to_string()),
            ),
            v2_separator(),
            row,
        ],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .remove_all_files()
        .file(VIDEO_FILENAME, video_mp4)
}

/// Builds the Components V2 closed card when the player quits or the session expires.
pub fn closed_draft(machine: &Machine, reason: &str) -> Draft {
    let player = crate::features::games::escape(&machine.player_name);
    let text = format!("### 🕹️ 3D Arcade Claw Machine — {player}\n{reason}");
    let card = v2_container(Some(ACCENT_MISS), vec![v2_text(text)]);
    Draft::new().v2().components(vec![card])
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_model::channel::message::MessageFlags;
    use twilight_model::channel::message::component::Component;

    fn assert_valid_v2_card(draft: &Draft) -> &[Component] {
        let flags = draft.flags.expect("V2 draft must set flags");
        assert!(
            flags.contains(MessageFlags::IS_COMPONENTS_V2),
            "V2 draft must include IS_COMPONENTS_V2"
        );
        assert!(
            draft.content.is_none(),
            "V2 draft must not set top-level content"
        );
        assert!(
            draft.embeds.is_none(),
            "V2 draft must not set top-level embeds"
        );

        let top = draft
            .components
            .as_ref()
            .expect("V2 draft needs components");
        assert_eq!(top.len(), 1, "expected a single top-level Container");
        match &top[0] {
            Component::Container(container) => {
                assert!(
                    container.components.len() <= 10,
                    "Container must have <= 10 children, got {}",
                    container.components.len()
                );
                &container.components
            }
            other => panic!("expected Container, got {other:?}"),
        }
    }

    #[test]
    fn grid_clamps_in_all_directions_and_normalizes() {
        let mut m = Machine::new(7, 42, "Cherry".to_string(), 123);
        assert_eq!((m.grid_x, m.grid_y), (0, 0));
        assert_eq!(m.claw_x(), 0.0);
        assert_eq!(m.claw_y(), 0.0);

        for _ in 0..10 {
            m.nudge(Direction::Left);
            m.nudge(Direction::Up);
        }
        assert_eq!(m.grid_x, GRID_MIN);
        assert_eq!(m.grid_y, GRID_MAX);
        assert_eq!(m.claw_x(), -1.0);
        assert_eq!(m.claw_y(), 1.0);
        // Further nudge at boundary returns false
        assert!(!m.nudge(Direction::Left));
        assert!(!m.nudge(Direction::Up));

        for _ in 0..20 {
            m.nudge(Direction::Right);
            m.nudge(Direction::Down);
        }
        assert_eq!(m.grid_x, GRID_MAX);
        assert_eq!(m.grid_y, GRID_MIN);
        assert_eq!(m.claw_x(), 1.0);
        assert_eq!(m.claw_y(), -1.0);
    }

    #[test]
    fn state_transitions_guard_drops_and_resets() {
        let mut m = Machine::new(11, 99, "Vivy".to_string(), 500);
        assert_eq!(m.phase, Phase::Aiming);
        assert!(m.nudge(Direction::Right));
        assert_eq!(m.grid_x, 1);

        assert!(m.begin_drop());
        assert_eq!(m.phase, Phase::Dropping);
        // Cannot nudge or double-drop while dropping
        assert!(!m.nudge(Direction::Left));
        assert!(!m.begin_drop());

        let outcome = DropOutcome {
            won: vec![WonPrize {
                id: 0,
                name: "Golden Crown Plush".to_string(),
                emoji: "👑".to_string(),
                rarity: "Legendary".to_string(),
            }],
            near_miss: false,
        };
        m.finish_drop(outcome.clone());
        assert_eq!(m.phase, Phase::Finished(outcome));

        m.reset(999);
        assert_eq!(m.phase, Phase::Aiming);
        assert_eq!((m.grid_x, m.grid_y), (0, 0));
        assert_eq!(m.seed, 999);
        assert!(m.prizes.is_none());

        m.close();
        assert_eq!(m.phase, Phase::Closed);
    }

    #[test]
    fn button_id_roundtrips() {
        let actions = [
            Action::Move(Direction::Left),
            Action::Move(Direction::Up),
            Action::Move(Direction::Down),
            Action::Move(Direction::Right),
            Action::Drop,
            Action::Reset,
            Action::PlayAgain,
            Action::Quit,
        ];
        for action in actions {
            let full = button_id(12345, action);
            let suffix = full
                .strip_prefix("games:claw:")
                .expect("starts with games:claw:");
            assert_eq!(parse_button(suffix), Some((12345, action)));
        }
        assert_eq!(parse_button("notanumber:left"), None);
        assert_eq!(parse_button("123:unknown"), None);
    }

    #[test]
    fn v2_layouts_match_discord_components_v2_rules() {
        let m = Machine::new(5, 1, "Alice".to_string(), 77);

        // 1. Aiming card
        let aim = aiming_draft(&m, Some(vec![1, 2, 3]));
        let children = assert_valid_v2_card(&aim);
        assert_eq!(children.len(), 5);
        assert!(matches!(children[0], Component::TextDisplay(_)));
        match &children[1] {
            Component::MediaGallery(g) => {
                assert_eq!(g.items[0].media.url, "attachment://claw_preview.png");
            }
            other => panic!("expected MediaGallery, got {other:?}"),
        }
        assert!(matches!(children[2], Component::Separator(_)));
        match &children[3] {
            Component::ActionRow(row) => assert_eq!(row.components.len(), 5),
            other => panic!("expected ActionRow 1 with 5 buttons, got {other:?}"),
        }
        match &children[4] {
            Component::ActionRow(row) => assert_eq!(row.components.len(), 2),
            other => panic!("expected ActionRow 2 with 2 buttons, got {other:?}"),
        }

        // 2. Grabbing card
        let grab = grabbing_draft(&m);
        let g_children = assert_valid_v2_card(&grab);
        assert_eq!(g_children.len(), 4);

        // 3. Result card (near-miss)
        let res = result_draft(
            &m,
            &DropOutcome {
                won: Vec::new(),
                near_miss: true,
            },
            vec![9, 8, 7],
        );
        let r_children = assert_valid_v2_card(&res);
        assert_eq!(r_children.len(), 4);
        match &r_children[1] {
            Component::MediaGallery(g) => {
                assert_eq!(g.items[0].media.url, "attachment://claw_play.mp4");
            }
            other => panic!("expected video MediaGallery, got {other:?}"),
        }

        // 4. Closed card
        let closed = closed_draft(&m, "Session ended.");
        let c_children = assert_valid_v2_card(&closed);
        assert_eq!(c_children.len(), 1);
    }
}
