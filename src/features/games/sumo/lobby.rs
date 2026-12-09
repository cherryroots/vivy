//! Pure Ragdoll Sumo lobby state, fighter palette, button IDs, embeds, and result formatting.
//! Nothing here talks to Discord or runs external processes.

use serde::Deserialize;
use twilight_interactions::command::{CommandOption, CreateOption};
use twilight_model::channel::message::Embed;
use twilight_model::channel::message::component::{ButtonStyle, Component};
use twilight_util::builder::embed::EmbedBuilder;

use crate::features::games::{COLOR, escape};
use crate::util::discord::{button, buttons, emoji};

pub const MIN_FIGHTERS: usize = 2;
pub const MAX_FIGHTERS: usize = 8;

/// High-contrast accent colors assigned to fighters in join order (RGB 0..=255).
pub const PALETTE: [[u8; 3]; MAX_FIGHTERS] = [
    [235, 72, 72],   // Crimson
    [61, 158, 245],  // Azure
    [56, 204, 133],  // Emerald
    [245, 189, 46],  // Gold
    [184, 92, 240],  // Violet
    [250, 122, 51],  // Tangerine
    [46, 209, 214],  // Teal
    [242, 102, 184], // Rose
];

const SWATCHES: [&str; MAX_FIGHTERS] = ["🔴", "🔵", "🟢", "🟡", "🟣", "🟠", "🩵", "🩷"];

/// Returns the accent RGB color for the `index`-th fighter.
pub fn fighter_color(index: usize) -> [u8; 3] {
    PALETTE[index % PALETTE.len()]
}

/// Returns the colored circle emoji matching `fighter_color(index)`.
pub fn color_swatch(index: usize) -> &'static str {
    SWATCHES[index % SWATCHES.len()]
}

/// Arena hazard mode passed to `scripts/mujoco_sumo.py`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, CommandOption, CreateOption)]
pub enum Hazard {
    #[option(name = "Sweeper bar", value = "sweeper")]
    Sweeper,
    #[option(name = "Falling boulders", value = "boulders")]
    Boulders,
    #[default]
    #[option(name = "Chaos (sweeper + boulders)", value = "chaos")]
    Chaos,
}

impl Hazard {
    /// JSON value expected by `scripts/mujoco_sumo.py`.
    pub fn as_str(self) -> &'static str {
        match self {
            Hazard::Sweeper => "sweeper",
            Hazard::Boulders => "boulders",
            Hazard::Chaos => "chaos",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Hazard::Sweeper => "Sweeper bar",
            Hazard::Boulders => "Falling boulders",
            Hazard::Chaos => "Chaos (sweeper + boulders)",
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            Hazard::Sweeper => "🚧",
            Hazard::Boulders => "☄️",
            Hazard::Chaos => "💥",
        }
    }
}

/// One server member entered in the sumo match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fighter {
    pub user_id: u64,
    pub name: String,
    pub color: [u8; 3],
}

/// Lifecycle of a sumo lobby.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyState {
    Open,
    Started,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOutcome {
    Joined,
    AlreadyIn,
    Full,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveOutcome {
    Left,
    NotIn,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOutcome {
    Started,
    NotHost,
    TooFew,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    NotHost,
    Closed,
}

/// Pure lobby state: tracks who has joined and transitions cleanly on Join/Leave/Start/Cancel.
#[derive(Debug, Clone)]
pub struct Lobby {
    pub host: u64,
    pub hazard: Hazard,
    pub fighters: Vec<Fighter>,
    pub state: LobbyState,
}

impl Lobby {
    /// Creates an open lobby with the host already entered as the first fighter.
    pub fn new(host_id: u64, host_name: String, hazard: Hazard) -> Self {
        let mut lobby = Lobby {
            host: host_id,
            hazard,
            fighters: Vec::new(),
            state: LobbyState::Open,
        };
        lobby.fighters.push(Fighter {
            user_id: host_id,
            name: host_name,
            color: fighter_color(0),
        });
        lobby
    }

    /// Reassigns fighter colors cleanly in slot order after roster changes.
    fn recolor(&mut self) {
        for (i, fighter) in self.fighters.iter_mut().enumerate() {
            fighter.color = fighter_color(i);
        }
    }

    pub fn join(&mut self, user_id: u64, name: String) -> JoinOutcome {
        if self.state != LobbyState::Open {
            return JoinOutcome::Closed;
        }
        if self.fighters.iter().any(|f| f.user_id == user_id) {
            return JoinOutcome::AlreadyIn;
        }
        if self.fighters.len() >= MAX_FIGHTERS {
            return JoinOutcome::Full;
        }
        let color = fighter_color(self.fighters.len());
        self.fighters.push(Fighter {
            user_id,
            name,
            color,
        });
        JoinOutcome::Joined
    }

    pub fn leave(&mut self, user_id: u64) -> LeaveOutcome {
        if self.state != LobbyState::Open {
            return LeaveOutcome::Closed;
        }
        let Some(pos) = self.fighters.iter().position(|f| f.user_id == user_id) else {
            return LeaveOutcome::NotIn;
        };
        self.fighters.remove(pos);
        self.recolor();
        LeaveOutcome::Left
    }

    pub fn start(&mut self, by_user: u64, is_admin: bool) -> StartOutcome {
        if self.state != LobbyState::Open {
            return StartOutcome::Closed;
        }
        if by_user != self.host && !is_admin {
            return StartOutcome::NotHost;
        }
        if self.fighters.len() < MIN_FIGHTERS {
            return StartOutcome::TooFew;
        }
        self.state = LobbyState::Started;
        StartOutcome::Started
    }

    pub fn cancel(&mut self, by_user: u64, is_admin: bool) -> CancelOutcome {
        if self.state != LobbyState::Open {
            return CancelOutcome::Closed;
        }
        if by_user != self.host && !is_admin {
            return CancelOutcome::NotHost;
        }
        self.state = LobbyState::Cancelled;
        CancelOutcome::Cancelled
    }
}

/// Lobby button actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Join,
    Leave,
    Start,
    Cancel,
}

/// Builds a button custom ID: `games:sumo:<game>:<action>`.
pub fn button_id(game: u32, action: Action) -> String {
    let key = match action {
        Action::Join => "join",
        Action::Leave => "leave",
        Action::Start => "start",
        Action::Cancel => "cancel",
    };
    format!("games:sumo:{game}:{key}")
}

/// Parses `<game>:<action>` after `games:sumo:` has been stripped by `games::on_component`.
pub fn parse_button(action: &str) -> Option<(u32, Action)> {
    let (game, what) = action.split_once(':')?;
    let game = game.parse().ok()?;
    let action = match what {
        "join" => Action::Join,
        "leave" => Action::Leave,
        "start" => Action::Start,
        "cancel" => Action::Cancel,
        _ => return None,
    };
    Some((game, action))
}

/// Renders the live sumo lobby embed and Join / Leave / Start / Cancel buttons.
pub fn lobby_message(game: u32, lobby: &Lobby, closes_at: i64) -> (Embed, Vec<Component>) {
    let mut lines = vec![
        format!(
            "<@{}> opened a **Ragdoll Sumo** ring! Press **Join** to step onto the dohyo \
             ({MIN_FIGHTERS} to {MAX_FIGHTERS} fighters). Lobby closes <t:{closes_at}:R>.",
            lobby.host
        ),
        format!(
            "**Hazard:** {} {}",
            lobby.hazard.emoji(),
            lobby.hazard.label()
        ),
        String::new(),
        format!("**Fighters ({}/{MAX_FIGHTERS}):**", lobby.fighters.len()),
    ];
    if lobby.fighters.is_empty() {
        lines.push("Nobody in the ring yet.".to_string());
    } else {
        for (i, fighter) in lobby.fighters.iter().enumerate() {
            lines.push(format!("{} {}", color_swatch(i), escape(&fighter.name)));
        }
    }

    let embed = EmbedBuilder::new()
        .title("🥋 Ragdoll Sumo Lobby")
        .description(lines.join("\n"))
        .color(COLOR)
        .build();

    let can_start = lobby.fighters.len() >= MIN_FIGHTERS;
    let is_full = lobby.fighters.len() >= MAX_FIGHTERS;
    let row = buttons([
        button(button_id(game, Action::Join), "Join", ButtonStyle::Success)
            .emoji(emoji("🥋"))
            .disabled(is_full),
        button(
            button_id(game, Action::Leave),
            "Leave",
            ButtonStyle::Secondary,
        ),
        button(
            button_id(game, Action::Start),
            "Start",
            ButtonStyle::Primary,
        )
        .emoji(emoji("🔔"))
        .disabled(!can_start),
        button(
            button_id(game, Action::Cancel),
            "Cancel",
            ButtonStyle::Danger,
        ),
    ]);

    (embed, vec![row])
}

/// Renders the lobby embed after it closes (started, cancelled, or timed out).
pub fn closed_lobby_embed(lobby: &Lobby, status: &str) -> Embed {
    let roster: Vec<String> = lobby
        .fighters
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{} {}", color_swatch(i), escape(&f.name)))
        .collect();
    let body = if roster.is_empty() {
        status.to_string()
    } else {
        format!("{status}\n\n**Fighters:** {}", roster.join(" · "))
    };
    EmbedBuilder::new()
        .title("🥋 Ragdoll Sumo")
        .description(body)
        .color(COLOR)
        .build()
}

/// One ring-out elimination returned by `scripts/mujoco_sumo.py`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Elimination {
    pub fighter_index: usize,
    pub at_secs: f64,
}

/// JSON output returned on stdout by `scripts/mujoco_sumo.py`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct MatchOutput {
    pub ok: bool,
    pub winner_index: usize,
    #[serde(default)]
    pub eliminations: Vec<Elimination>,
    pub duration_secs: f64,
    pub video_path: String,
}

/// Formats the post-match summary message posted alongside the MP4 replay.
pub fn format_match_result(fighters: &[Fighter], hazard: Hazard, output: &MatchOutput) -> String {
    let winner = fighters
        .get(output.winner_index)
        .map(|f| {
            format!(
                "{} **{}**",
                color_swatch(output.winner_index),
                escape(&f.name)
            )
        })
        .unwrap_or_else(|| "**Unknown fighter**".to_string());

    let mut lines = vec![format!(
        "🏆 **Ragdoll Sumo Winner:** {winner} ({} {}, {:.1}s)",
        hazard.emoji(),
        hazard.label(),
        output.duration_secs
    )];

    if output.eliminations.is_empty() {
        lines.push("Nobody fell off the ring — winner decided closest to center!".to_string());
    } else {
        lines.push(String::new());
        lines.push("**Elimination order:**".to_string());
        for (order, elim) in output.eliminations.iter().enumerate() {
            let label = fighters
                .get(elim.fighter_index)
                .map(|f| format!("{} {}", color_swatch(elim.fighter_index), escape(&f.name)))
                .unwrap_or_else(|| format!("Fighter {}", elim.fighter_index + 1));
            lines.push(format!(
                "{}. {label} — ring out at {:.1}s",
                order + 1,
                elim.at_secs
            ));
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_join_leave_and_capacity_transitions() {
        let mut lobby = Lobby::new(1, "Cherry".into(), Hazard::Chaos);
        assert_eq!(lobby.fighters.len(), 1);
        assert_eq!(lobby.fighters[0].color, PALETTE[0]);

        // Duplicate join is ignored cleanly.
        assert_eq!(lobby.join(1, "Cherry".into()), JoinOutcome::AlreadyIn);

        // Fill up to MAX_FIGHTERS (8).
        for id in 2..=8 {
            assert_eq!(lobby.join(id, format!("P{id}")), JoinOutcome::Joined);
        }
        assert_eq!(lobby.fighters.len(), MAX_FIGHTERS);
        assert_eq!(lobby.join(9, "Extra".into()), JoinOutcome::Full);

        // Leaving frees a slot and recolors remaining fighters cleanly.
        assert_eq!(lobby.leave(2), LeaveOutcome::Left);
        assert_eq!(lobby.fighters.len(), MAX_FIGHTERS - 1);
        assert_eq!(lobby.fighters[1].user_id, 3);
        assert_eq!(lobby.fighters[1].color, PALETTE[1]);
        assert_eq!(lobby.leave(999), LeaveOutcome::NotIn);

        // New fighter can now join.
        assert_eq!(lobby.join(9, "Extra".into()), JoinOutcome::Joined);
        assert_eq!(lobby.fighters.len(), MAX_FIGHTERS);
    }

    #[test]
    fn lobby_start_and_cancel_permissions_and_closed_guard() {
        let mut lobby = Lobby::new(10, "Host".into(), Hazard::Sweeper);

        // Cannot start with only 1 fighter, and non-host cannot start.
        assert_eq!(lobby.start(20, false), StartOutcome::NotHost);
        assert_eq!(lobby.start(10, false), StartOutcome::TooFew);

        assert_eq!(lobby.join(20, "Challenger".into()), JoinOutcome::Joined);
        assert_eq!(lobby.cancel(20, false), CancelOutcome::NotHost);
        assert_eq!(lobby.start(10, false), StartOutcome::Started);
        assert_eq!(lobby.state, LobbyState::Started);

        // Once started, all further mutations return Closed.
        assert_eq!(lobby.join(30, "Late".into()), JoinOutcome::Closed);
        assert_eq!(lobby.leave(20), LeaveOutcome::Closed);
        assert_eq!(lobby.start(10, true), StartOutcome::Closed);
        assert_eq!(lobby.cancel(10, true), CancelOutcome::Closed);
    }

    #[test]
    fn admin_can_cancel_another_hosts_lobby() {
        let mut lobby = Lobby::new(10, "Host".into(), Hazard::Boulders);
        assert_eq!(lobby.cancel(99, true), CancelOutcome::Cancelled);
        assert_eq!(lobby.state, LobbyState::Cancelled);
    }

    #[test]
    fn button_ids_round_trip() {
        for action in [Action::Join, Action::Leave, Action::Start, Action::Cancel] {
            let id = button_id(42, action);
            let stripped = id.strip_prefix("games:sumo:").unwrap();
            assert_eq!(parse_button(stripped), Some((42, action)));
        }
        assert_eq!(parse_button("42:unknown"), None);
        assert_eq!(parse_button("notanumber:join"), None);
    }

    #[test]
    fn fighter_palette_has_distinct_colors_and_wraps() {
        assert_eq!(PALETTE.len(), MAX_FIGHTERS);
        for i in 0..MAX_FIGHTERS {
            for j in (i + 1)..MAX_FIGHTERS {
                assert_ne!(fighter_color(i), fighter_color(j));
            }
            assert!(!color_swatch(i).is_empty());
        }
        assert_eq!(fighter_color(MAX_FIGHTERS), fighter_color(0));
    }

    #[test]
    fn format_result_lists_winner_and_elimination_order() {
        let fighters = vec![
            Fighter {
                user_id: 1,
                name: "_Cherry_".into(),
                color: fighter_color(0),
            },
            Fighter {
                user_id: 2,
                name: "Vivy".into(),
                color: fighter_color(1),
            },
            Fighter {
                user_id: 3,
                name: "Moss".into(),
                color: fighter_color(2),
            },
        ];
        let output = MatchOutput {
            ok: true,
            winner_index: 0,
            eliminations: vec![
                Elimination {
                    fighter_index: 2,
                    at_secs: 2.76,
                },
                Elimination {
                    fighter_index: 1,
                    at_secs: 4.5,
                },
            ],
            duration_secs: 5.7,
            video_path: "/tmp/sumo.mp4".into(),
        };
        let text = format_match_result(&fighters, Hazard::Chaos, &output);
        assert!(text.contains("🏆 **Ragdoll Sumo Winner:** 🔴 **\\_Cherry\\_**"));
        assert!(text.contains("1. 🟢 Moss — ring out at 2.8s"));
        assert!(text.contains("2. 🔵 Vivy — ring out at 4.5s"));
    }

    #[test]
    fn format_result_handles_timeout_with_no_eliminations() {
        let fighters = vec![
            Fighter {
                user_id: 1,
                name: "A".into(),
                color: fighter_color(0),
            },
            Fighter {
                user_id: 2,
                name: "B".into(),
                color: fighter_color(1),
            },
        ];
        let output = MatchOutput {
            ok: true,
            winner_index: 1,
            eliminations: vec![],
            duration_secs: 10.0,
            video_path: "/tmp/sumo.mp4".into(),
        };
        let text = format_match_result(&fighters, Hazard::Sweeper, &output);
        assert!(text.contains("🔵 **B**"));
        assert!(text.contains("closest to center"));
    }
}
