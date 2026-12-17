//! Pure 3D Physics Jenga state, rules, custom IDs, and Discord Components V2 card builders.
//! Nothing here talks to Discord or spawns external processes.

use serde::{Deserialize, Serialize};
use twilight_model::channel::message::component::ButtonStyle;

use crate::util::discord::{
    Draft, button, buttons, emoji, menu, menu_option, menu_row, no_pings, v2_container, v2_media,
    v2_separator, v2_text,
};

/// Total layers in a fresh Jenga tower.
pub const NUM_ROWS: u8 = 12;

/// Highest row players are allowed to pull from (the top 2 rows are locked per Jenga rules).
pub const MAX_PULLABLE_ROW: u8 = NUM_ROWS - 2;

/// Four orbital camera angles (in degrees) cycled by the Rotate button.
pub const CAMERA_ANGLES: [f64; 4] = [45.0, 135.0, 225.0, 315.0];

/// Warm wood-gold accent for an active tower card.
pub const ACCENT_PLAYING: u32 = 0xE5A836;
/// Emerald accent after a block pull survives.
pub const ACCENT_SURVIVED: u32 = 0x38CC85;
/// Crimson accent when the tower collapses or a player resigns.
pub const ACCENT_COLLAPSED: u32 = 0xEB4848;

/// Which of the three side-by-side slots in a Jenga row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    Left = 0,
    Center = 1,
    Right = 2,
}

impl Slot {
    pub fn index(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Slot::Left => "Left",
            Slot::Center => "Center",
            Slot::Right => "Right",
        }
    }
}

/// Exact persisted 3D pose of one wooden block in the tower, matching `scripts/mujoco_jenga.py`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlockState {
    pub id: String,
    pub row: u8,
    pub slot: u8,
    pub pos: [f64; 3],
    pub quat: [f64; 4],
}

/// Current lifecycle phase of a Jenga match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameStatus {
    /// Waiting for the active player to choose a row and pull a block.
    Playing,
    /// Showing the MP4 replay of a successful pull before switching to the next turn's preview.
    ShowingPull { actor: u64, row: u8, slot: Slot },
    /// The tower collapsed on `loser`'s pull.
    Collapsed {
        loser: u64,
        winner: Option<u64>,
        fell_count: usize,
        row: u8,
        slot: Slot,
    },
    /// A player resigned.
    Resigned { loser: u64, winner: Option<u64> },
}

/// How the current player pulls a block out of the tower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullStyle {
    /// Smooth, careful extraction with tight lateral finger guidance.
    #[default]
    Steady,
    /// Fast, risky yank: ~3× pull speed with a slight lateral jerk (uses inertia, higher topple risk).
    Tug,
}

impl PullStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steady => "steady",
            Self::Tug => "tug",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Steady => Self::Tug,
            Self::Tug => Self::Steady,
        }
    }
}

/// Whether the active player pulls the block toward the camera or pushes it out the far side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MoveDirection {
    #[default]
    Pull,
    Push,
}

impl MoveDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Pull => Self::Push,
            Self::Push => Self::Pull,
        }
    }
}

/// Full in-memory state for one channel's 3D Jenga game.
#[derive(Debug, Clone)]
pub struct GameState {
    pub game_id: u32,
    pub players: Vec<u64>,
    pub turn_index: usize,
    pub turn_number: u32,
    pub pulls_completed: u32,
    pub pulls_by_player: [u32; 2],
    pub selected_row: u8,
    pub angle_index: usize,
    pub pull_style: PullStyle,
    pub move_direction: MoveDirection,
    pub blocks: Vec<BlockState>,
    pub status: GameStatus,
}

impl GameState {
    /// Creates a new game state for solo practice (`opponent == None`) or a 2-player duel.
    pub fn new(game_id: u32, player1: u64, opponent: Option<u64>) -> Self {
        let mut players = vec![player1];
        if let Some(opp) = opponent {
            players.push(opp);
        }
        Self {
            game_id,
            players,
            turn_index: 0,
            turn_number: 1,
            pulls_completed: 0,
            pulls_by_player: [0, 0],
            selected_row: 5,
            angle_index: 0,
            pull_style: PullStyle::Steady,
            move_direction: MoveDirection::Pull,
            blocks: Vec::new(),
            status: GameStatus::Playing,
        }
    }

    pub fn is_solo(&self) -> bool {
        self.players.len() == 1
    }

    /// Lets a second player join an active solo Jenga tower as Player 2.
    pub fn join_as_player2(&mut self, user_id: u64) -> bool {
        if !self.is_solo() || self.is_finished() || self.is_player(user_id) {
            return false;
        }
        self.players.push(user_id);
        true
    }

    pub fn is_finished(&self) -> bool {
        matches!(
            self.status,
            GameStatus::Collapsed { .. } | GameStatus::Resigned { .. }
        )
    }

    pub fn current_player(&self) -> u64 {
        self.players[self.turn_index % self.players.len()]
    }

    pub fn is_player(&self, user_id: u64) -> bool {
        self.players.contains(&user_id)
    }

    pub fn opponent_of(&self, user_id: u64) -> Option<u64> {
        self.players.iter().copied().find(|&id| id != user_id)
    }

    pub fn angle_deg(&self) -> f64 {
        CAMERA_ANGLES[self.angle_index % CAMERA_ANGLES.len()]
    }

    pub fn rotate(&mut self) {
        self.angle_index = (self.angle_index + 1) % CAMERA_ANGLES.len();
    }

    pub fn toggle_pull_style(&mut self) {
        self.pull_style = self.pull_style.toggle();
    }

    pub fn toggle_move_direction(&mut self) {
        self.move_direction = self.move_direction.toggle();
    }

    /// Returns whether `row` is within the legal Jenga pull range (`1..=10`).
    pub fn is_pullable_row(row: u8) -> bool {
        (1..=MAX_PULLABLE_ROW).contains(&row)
    }

    /// Returns whether `(row, slot)` is currently present in the tower.
    pub fn has_slot(&self, row: u8, slot: Slot) -> bool {
        self.blocks
            .iter()
            .any(|b| b.row == row && b.slot == slot.index())
    }

    /// Returns `[left_present, center_present, right_present]` for `row`.
    pub fn row_slots(&self, row: u8) -> [bool; 3] {
        [
            self.has_slot(row, Slot::Left),
            self.has_slot(row, Slot::Center),
            self.has_slot(row, Slot::Right),
        ]
    }

    /// Returns `true` iff `(row, slot)` is legal to pull right now.
    pub fn is_valid_pull(&self, row: u8, slot: Slot) -> bool {
        Self::is_pullable_row(row) && self.has_slot(row, slot)
    }

    /// Selects a pullable row (`1..=10`). Returns `false` if out of range.
    pub fn select_row(&mut self, row: u8) -> bool {
        if !Self::is_pullable_row(row) {
            return false;
        }
        self.selected_row = row;
        true
    }

    /// Returns the 3 slots in `row` ordered strictly screen-left -> center -> screen-right
    /// for the current camera angle, paired with their visual button label (`Left (Near)` /
    /// `Left (Far)` / `Center` / `Right (Near)` / `Right (Far)`) and short HUD code (`L`/`C`/`R`).
    pub fn visual_slots(&self, row: u8) -> [(Slot, &'static str, &'static str); 3] {
        let angle_idx = self.angle_index % CAMERA_ANGLES.len();
        let is_odd = row % 2 == 1;
        let reversed = if is_odd {
            matches!(angle_idx, 0 | 3)
        } else {
            matches!(angle_idx, 2 | 3)
        };
        let (left_slot, right_slot) = if reversed {
            (Slot::Right, Slot::Left)
        } else {
            (Slot::Left, Slot::Right)
        };
        let left_is_near = angle_idx.is_multiple_of(2) != is_odd;
        let (left_label, right_label) = if left_is_near {
            ("Left (Near)", "Right (Far)")
        } else {
            ("Left (Far)", "Right (Near)")
        };
        [
            (left_slot, left_label, "L"),
            (Slot::Center, "Center", "C"),
            (right_slot, right_label, "R"),
        ]
    }

    /// Formats the remaining slots in `row` in screen-left-to-right order (`"L · C · R"`).
    pub fn format_row_slots(&self, row: u8) -> String {
        self.visual_slots(row)
            .into_iter()
            .map(|(slot, _, short)| {
                if self.has_slot(row, slot) {
                    short
                } else {
                    "—"
                }
            })
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// Records the physical outcome of a pull from `scripts/mujoco_jenga.py`.
    pub fn apply_pull_result(
        &mut self,
        actor: u64,
        row: u8,
        slot: Slot,
        blocks_after: Vec<BlockState>,
        collapsed: bool,
        fell_count: usize,
    ) {
        self.blocks = blocks_after;
        if collapsed {
            self.status = GameStatus::Collapsed {
                loser: actor,
                winner: self.opponent_of(actor),
                fell_count,
                row,
                slot,
            };
        } else {
            self.pulls_completed += 1;
            if let Some(pos) = self.players.iter().position(|&id| id == actor)
                && pos < self.pulls_by_player.len()
            {
                self.pulls_by_player[pos] += 1;
            }
            self.turn_number += 1;
            self.turn_index = (self.turn_index + 1) % self.players.len();
            self.ensure_selected_row_has_blocks();
            self.status = GameStatus::ShowingPull { actor, row, slot };
        }
    }

    /// Records a jammed pull where the target block remained load-bearing in the tower:
    /// updates block poses (preserving the jammed block), advances the turn, and keeps
    /// `pulls_completed` / `pulls_by_player` unchanged.
    pub fn apply_jammed_pull(&mut self, next_blocks: Vec<BlockState>) {
        let actor = self.current_player();
        self.blocks = next_blocks;
        self.turn_number += 1;
        if !self.players.is_empty() {
            self.turn_index = (self.turn_index + 1) % self.players.len();
        }
        self.ensure_selected_row_has_blocks();
        self.status = GameStatus::ShowingPull {
            actor,
            row: self.selected_row,
            slot: Slot::Center,
        };
    }

    /// Switches from `ShowingPull` back to `Playing` for the next player's move.
    pub fn begin_next_turn(&mut self) {
        if matches!(self.status, GameStatus::ShowingPull { .. }) {
            self.status = GameStatus::Playing;
        }
    }

    /// Marks `actor` as having resigned.
    pub fn resign(&mut self, actor: u64) {
        self.status = GameStatus::Resigned {
            loser: actor,
            winner: self.opponent_of(actor),
        };
    }

    /// Resets the tower for a rematch with the same players (swapping starter in a duel).
    pub fn reset_for_rematch(&mut self, new_game_id: u32, fresh_blocks: Vec<BlockState>) {
        if self.players.len() == 2 {
            self.players.swap(0, 1);
        }
        self.game_id = new_game_id;
        self.turn_index = 0;
        self.turn_number = 1;
        self.pulls_completed = 0;
        self.pulls_by_player = [0, 0];
        self.selected_row = 5;
        self.angle_index = 0;
        self.pull_style = PullStyle::Steady;
        self.move_direction = MoveDirection::default();
        self.blocks = fresh_blocks;
        self.status = GameStatus::Playing;
    }

    /// If the currently selected row has no blocks left, move selection to the nearest non-empty
    /// pullable row.
    fn ensure_selected_row_has_blocks(&mut self) {
        if self.row_slots(self.selected_row).iter().any(|&p| p) {
            return;
        }
        if let Some(row) = (1..=MAX_PULLABLE_ROW).find(|&r| self.row_slots(r).iter().any(|&p| p)) {
            self.selected_row = row;
        }
    }
}

/// Interactive controls on a Jenga Components V2 card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    SelectRow,
    Pull(Slot),
    ToggleStyle,
    ToggleDirection,
    Rotate,
    Join,
    Resign,
    ConfirmResign(u64),
    CancelResign,
    NextTurn,
    NewTower,
}

/// Builds the full `custom_id` routed through `Games::on_component` -> `jenga::on_component`.
pub fn action_id(game_id: u32, action: Action) -> String {
    match action {
        Action::SelectRow => format!("games:jenga:{game_id}:row"),
        Action::Pull(Slot::Left) => format!("games:jenga:{game_id}:pull_l"),
        Action::Pull(Slot::Center) => format!("games:jenga:{game_id}:pull_c"),
        Action::Pull(Slot::Right) => format!("games:jenga:{game_id}:pull_r"),
        Action::ToggleStyle => format!("games:jenga:{game_id}:style"),
        Action::ToggleDirection => format!("games:jenga:{game_id}:dir"),
        Action::Rotate => format!("games:jenga:{game_id}:rotate"),
        Action::Join => format!("games:jenga:{game_id}:join"),
        Action::Resign => format!("games:jenga:{game_id}:resign"),
        Action::ConfirmResign(msg_id) => format!("games:jenga:{game_id}:resign_ok:{msg_id}"),
        Action::CancelResign => format!("games:jenga:{game_id}:resign_no"),
        Action::NextTurn => format!("games:jenga:{game_id}:next"),
        Action::NewTower => format!("games:jenga:{game_id}:new"),
    }
}

/// Parses the suffix after `games:jenga:` into `(game_id, Action)`.
pub fn parse_action(action: &str) -> Option<(u32, Action)> {
    let (id_str, verb) = action.split_once(':')?;
    let game_id = id_str.parse::<u32>().ok()?;
    if let Some(msg_str) = verb.strip_prefix("resign_ok:") {
        let msg_id = msg_str.parse::<u64>().ok().filter(|&id| id > 0)?;
        return Some((game_id, Action::ConfirmResign(msg_id)));
    }
    let parsed = match verb {
        "row" => Action::SelectRow,
        "pull_l" => Action::Pull(Slot::Left),
        "pull_c" => Action::Pull(Slot::Center),
        "pull_r" => Action::Pull(Slot::Right),
        "style" => Action::ToggleStyle,
        "dir" => Action::ToggleDirection,
        "rotate" => Action::Rotate,
        "join" => Action::Join,
        "resign" => Action::Resign,
        "resign_no" => Action::CancelResign,
        "next" => Action::NextTurn,
        "new" => Action::NewTower,
        _ => return None,
    };
    Some((game_id, parsed))
}

/// Renders the main interactive Components V2 card showing the labeled 3D tower preview,
/// row selector menu, and Pull / Rotate / Resign controls.
pub fn tower_card(game: &GameState, preview_png: impl AsRef<[u8]>) -> Draft {
    let player = game.current_player();
    let row = game.selected_row;
    let angle = game.angle_deg() as i32;
    let slots_text = game.format_row_slots(row);
    let mode_tag = if game.is_solo() {
        "Solo Practice".to_string()
    } else {
        format!("<@{}> vs <@{}>", game.players[0], game.players[1])
    };

    let header = format!(
        "## 🧱 3D Physics Jenga\n\
         **Turn {}** · <@{player}>'s move · Selected: **Row {row}** (`{slots_text}`)\n\
         *{mode_tag} · {} blocks standing · View {angle}° · Rows 11–12 locked*",
        game.turn_number,
        game.blocks.len(),
    );

    let options = (1..=MAX_PULLABLE_ROW).rev().map(|r| {
        let label = format!("Row {r} ({})", game.format_row_slots(r));
        menu_option(label, r.to_string()).default(r == row)
    });
    let row_menu = menu_row(
        menu(action_id(game.game_id, Action::SelectRow), options)
            .placeholder(format!("Select row to pull (current: Row {row})")),
    );

    let (pull_btn_style, style_label, style_emoji, style_btn_style) = match game.pull_style {
        PullStyle::Steady => (
            ButtonStyle::Primary,
            "Mode: Steady",
            "🐢",
            ButtonStyle::Secondary,
        ),
        PullStyle::Tug => (
            ButtonStyle::Danger,
            "Mode: Tug (Risky!)",
            "⚡",
            ButtonStyle::Primary,
        ),
    };
    let (dir_label, dir_emoji, dir_btn_style) = match game.move_direction {
        MoveDirection::Pull => ("Dir: Pull", "🧲", ButtonStyle::Secondary),
        MoveDirection::Push => ("Dir: Push", "👉", ButtonStyle::Primary),
    };
    let pull_verb = match (game.move_direction, game.pull_style) {
        (MoveDirection::Pull, PullStyle::Steady) => "Pull",
        (MoveDirection::Pull, PullStyle::Tug) => "Tug",
        (MoveDirection::Push, PullStyle::Steady) => "Push",
        (MoveDirection::Push, PullStyle::Tug) => "Shove",
    };

    let [
        (left_slot, left_label, _),
        (center_slot, center_label, _),
        (right_slot, right_label, _),
    ] = game.visual_slots(row);
    let pull_row = buttons([
        button(
            action_id(game.game_id, Action::Pull(left_slot)),
            format!("{pull_verb} {left_label}"),
            pull_btn_style,
        )
        .emoji(emoji("⬅️"))
        .disabled(!game.is_valid_pull(row, left_slot)),
        button(
            action_id(game.game_id, Action::Pull(center_slot)),
            format!("{pull_verb} {center_label}"),
            pull_btn_style,
        )
        .emoji(emoji("⬆️"))
        .disabled(!game.is_valid_pull(row, center_slot)),
        button(
            action_id(game.game_id, Action::Pull(right_slot)),
            format!("{pull_verb} {right_label}"),
            pull_btn_style,
        )
        .emoji(emoji("➡️"))
        .disabled(!game.is_valid_pull(row, right_slot)),
    ]);

    let mut util_btns = vec![
        button(
            action_id(game.game_id, Action::ToggleStyle),
            style_label,
            style_btn_style,
        )
        .emoji(emoji(style_emoji)),
        button(
            action_id(game.game_id, Action::ToggleDirection),
            dir_label,
            dir_btn_style,
        )
        .emoji(emoji(dir_emoji)),
        button(
            action_id(game.game_id, Action::Rotate),
            "Rotate",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
    ];
    if game.is_solo() {
        util_btns.push(
            button(
                action_id(game.game_id, Action::Join),
                "Join as Player 2",
                ButtonStyle::Success,
            )
            .emoji(emoji("🤝")),
        );
    }
    util_btns.push(
        button(
            action_id(game.game_id, Action::Resign),
            "Resign",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🏳️")),
    );
    let utility_row = buttons(util_btns);

    let card = v2_container(
        Some(ACCENT_PLAYING),
        vec![
            v2_text(header),
            v2_media(
                "jenga_tower.png",
                Some(format!(
                    "3D Jenga tower at {angle} degrees with Row {row} selected"
                )),
            ),
            v2_separator(),
            row_menu,
            pull_row,
            utility_row,
        ],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
        .file("jenga_tower.png", preview_png.as_ref().to_vec())
}

/// Renders a locked temporary Components V2 card that keeps the existing `jenga_tower.png`
/// attached (no `.remove_all_files()`) during `SelectRow` / `Rotate` so the tower doesn't
/// disappear and jump the chat layout while the new angle/highlight renders.
pub fn updating_tower_card(game: &GameState, status_line: &str) -> Draft {
    let header = format!(
        "## 🧱 3D Physics Jenga\n\
         ⏳ **{status_line}**\n\
         *Turn {} · {} blocks standing · Controls locked while updating view…*",
        game.turn_number,
        game.blocks.len(),
    );

    let locked = buttons([button(
        format!("games:jenga:{}:busy", game.game_id),
        "Updating view…",
        ButtonStyle::Secondary,
    )
    .emoji(emoji("⏳"))
    .disabled(true)]);

    let card = v2_container(
        Some(ACCENT_PLAYING),
        vec![
            v2_text(header),
            v2_media("jenga_tower.png", Some("3D Jenga tower (updating)".into())),
            v2_separator(),
            locked,
        ],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
}

/// Ephemeral 2-step confirmation shown when a player or admin clicks Resign on a Jenga card.
pub fn resign_confirm_card(game_id: u32, board_msg_id: u64, is_admin_cancel: bool) -> Draft {
    let (prompt, label) = if is_admin_cancel {
        (
            "🛑 **Cancel and void this Jenga game?**\n-# Voided games are not counted on the leaderboard.",
            "Confirm Cancel",
        )
    } else {
        (
            "🏳️ **Are you sure you want to resign this Jenga game?**",
            "Confirm Resign",
        )
    };
    let row = buttons([
        button(
            action_id(game_id, Action::ConfirmResign(board_msg_id)),
            label,
            ButtonStyle::Danger,
        )
        .emoji(emoji("🏳️")),
        button(
            action_id(game_id, Action::CancelResign),
            "Keep Playing",
            ButtonStyle::Secondary,
        ),
    ]);
    Draft::new()
        .content(prompt)
        .components(vec![row])
        .allowed_mentions(no_pings())
        .ephemeral()
}

/// Renders a locked temporary Components V2 card while MuJoCo is simulating/rendering a move
/// so buttons cannot be clicked twice while the render is in flight.
pub fn rendering_card(game: &GameState, status_line: &str) -> Draft {
    let header = format!(
        "## 🧱 3D Physics Jenga\n\
         ⏳ **{status_line}**\n\
         *Turn {} · {} blocks standing · Controls locked while rendering…*",
        game.turn_number,
        game.blocks.len(),
    );

    let locked = buttons([button(
        format!("games:jenga:{}:busy", game.game_id),
        "Rendering physics…",
        ButtonStyle::Secondary,
    )
    .emoji(emoji("⏳"))
    .disabled(true)]);

    let card = v2_container(
        Some(ACCENT_PLAYING),
        vec![v2_text(header), v2_separator(), locked],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
}

/// Renders the Components V2 card after a pull succeeds, showing the pull MP4 and a
/// `Next Turn` button to switch back to the crisp labeled tower preview.
pub fn pull_survived_card(
    game: &GameState,
    actor: u64,
    row: u8,
    slot: Slot,
    video_mp4: Vec<u8>,
) -> Draft {
    let next_player = game.current_player();
    let header = format!(
        "## 🧱 3D Physics Jenga — Tower Holds!\n\
         <@{actor}> cleanly pulled **Row {row} {}**! ({} blocks standing · {} pulls survived)\n\
         Up next: **Turn {} · <@{next_player}>**",
        slot.label(),
        game.blocks.len(),
        game.pulls_completed,
        game.turn_number,
    );

    let controls = buttons([
        button(
            action_id(game.game_id, Action::NextTurn),
            "Next Turn",
            ButtonStyle::Primary,
        )
        .emoji(emoji("➡️")),
        button(
            action_id(game.game_id, Action::Resign),
            "Resign",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🏳️")),
    ]);

    let card = v2_container(
        Some(ACCENT_SURVIVED),
        vec![
            v2_text(header),
            v2_media(
                "jenga_move.mp4",
                Some(format!(
                    "3D physics pull of Row {row} {} — tower holds",
                    slot.label()
                )),
            ),
            v2_separator(),
            controls,
        ],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
        .file("jenga_move.mp4", video_mp4)
}

/// Renders the Components V2 card when a pulled block stays jammed/load-bearing in the tower,
/// preserving the block and passing the turn without awarding a pull point.
pub fn pull_jammed_card(
    game: &GameState,
    actor: u64,
    row: u8,
    slot: Slot,
    video_mp4: Vec<u8>,
) -> Draft {
    let next_player = game.current_player();
    let header = format!(
        "## 🧱 3D Physics Jenga — Block Jammed!\n\
         <@{actor}> tried **Row {row} {}**, but it stayed pinched under load and remained in the tower! \
         ({} blocks standing · {} pulls survived)\n\
         Up next: **Turn {} · <@{next_player}>**",
        slot.label(),
        game.blocks.len(),
        game.pulls_completed,
        game.turn_number,
    );

    let controls = buttons([
        button(
            action_id(game.game_id, Action::NextTurn),
            "Next Turn",
            ButtonStyle::Primary,
        )
        .emoji(emoji("➡️")),
        button(
            action_id(game.game_id, Action::Resign),
            "Resign",
            ButtonStyle::Danger,
        )
        .emoji(emoji("🏳️")),
    ]);

    let card = v2_container(
        Some(ACCENT_PLAYING),
        vec![
            v2_text(header),
            v2_media(
                "jenga_move.mp4",
                Some(format!(
                    "3D physics attempt on Row {row} {} — block stayed jammed",
                    slot.label()
                )),
            ),
            v2_separator(),
            controls,
        ],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
        .file("jenga_move.mp4", video_mp4)
}

/// Renders the Components V2 card when the tower collapses, featuring the collapse MP4,
/// winner callout, and a `New Tower` rematch button.
pub fn collapse_card(
    game: &GameState,
    loser: u64,
    winner: Option<u64>,
    fell_count: usize,
    row: u8,
    slot: Slot,
    video_mp4: Vec<u8>,
) -> Draft {
    let outcome = match winner {
        Some(win_id) => format!("🏆 **Winner:** <@{win_id}>"),
        None => format!(
            "📊 Survived **{}** successful pull{}!",
            game.pulls_completed,
            if game.pulls_completed == 1 { "" } else { "s" }
        ),
    };

    let header = format!(
        "## 💥 TIMBER! Tower Collapsed!\n\
         <@{loser}> pulled **Row {row} {}** on Turn {} and toppled **{fell_count} block{}**!\n\
         {outcome}",
        slot.label(),
        game.turn_number,
        if fell_count == 1 { "" } else { "s" },
    );

    let controls = buttons([button(
        action_id(game.game_id, Action::NewTower),
        "New Tower",
        ButtonStyle::Success,
    )
    .emoji(emoji("🧱"))]);

    let card = v2_container(
        Some(ACCENT_COLLAPSED),
        vec![
            v2_text(header),
            v2_media(
                "jenga_move.mp4",
                Some(format!(
                    "3D physics Jenga collapse after pulling Row {row} {}",
                    slot.label()
                )),
            ),
            v2_separator(),
            controls,
        ],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
        .file("jenga_move.mp4", video_mp4)
}

/// Renders the Components V2 card when a player resigns.
pub fn resigned_card(game: &GameState, loser: u64, winner: Option<u64>) -> Draft {
    let outcome = match winner {
        Some(win_id) => format!("🏆 **Winner:** <@{win_id}>"),
        None => format!(
            "📊 Completed **{}** pull{} before stopping.",
            game.pulls_completed,
            if game.pulls_completed == 1 { "" } else { "s" }
        ),
    };

    let header = format!(
        "## 🏳️ 3D Physics Jenga — Resigned\n\
         <@{loser}> stepped away from the tower on Turn {}.\n\
         {outcome}",
        game.turn_number,
    );

    let controls = buttons([button(
        action_id(game.game_id, Action::NewTower),
        "New Tower",
        ButtonStyle::Success,
    )
    .emoji(emoji("🧱"))]);

    let card = v2_container(
        Some(ACCENT_COLLAPSED),
        vec![v2_text(header), v2_separator(), controls],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
}

/// Renders the Components V2 card when a non-player admin cancels/voids a Jenga match.
pub fn cancelled_card(game: &GameState, admin_id: u64) -> Draft {
    let header = format!(
        "## 🛑 3D Physics Jenga — Cancelled\n\
         <@{admin_id}> ended this match on Turn {} *(voided — not counted on the leaderboard)*.",
        game.turn_number,
    );

    let controls = buttons([button(
        action_id(game.game_id, Action::NewTower),
        "New Tower",
        ButtonStyle::Success,
    )
    .emoji(emoji("🧱"))]);

    let card = v2_container(
        Some(ACCENT_COLLAPSED),
        vec![v2_text(header), v2_separator(), controls],
    );

    Draft::new()
        .v2()
        .components(vec![card])
        .allowed_mentions(no_pings())
        .remove_all_files()
}

/// Renders a finished card without re-attaching a video, used to restore the `New Tower`
/// button if rendering a rematch fails.
pub fn finished_recovery_card(game: &GameState) -> Draft {
    match game.status {
        GameStatus::Collapsed {
            loser,
            winner,
            fell_count,
            row,
            slot,
        } => {
            let outcome = match winner {
                Some(win_id) => format!("🏆 **Winner:** <@{win_id}>"),
                None => format!(
                    "📊 Survived **{}** successful pull{}!",
                    game.pulls_completed,
                    if game.pulls_completed == 1 { "" } else { "s" }
                ),
            };
            let header = format!(
                "## 💥 TIMBER! Tower Collapsed!\n\
                 <@{loser}> pulled **Row {row} {}** on Turn {} and toppled **{fell_count} block{}**!\n\
                 {outcome}",
                slot.label(),
                game.turn_number,
                if fell_count == 1 { "" } else { "s" },
            );
            let controls = buttons([button(
                action_id(game.game_id, Action::NewTower),
                "New Tower",
                ButtonStyle::Success,
            )
            .emoji(emoji("🧱"))]);
            let card = v2_container(
                Some(ACCENT_COLLAPSED),
                vec![v2_text(header), v2_separator(), controls],
            );
            Draft::new()
                .v2()
                .components(vec![card])
                .allowed_mentions(no_pings())
                .remove_all_files()
        }
        GameStatus::Resigned { loser, winner } => resigned_card(game, loser, winner),
        GameStatus::Playing | GameStatus::ShowingPull { .. } => rendering_card(game, "Tower ready"),
    }
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;
    use twilight_model::channel::message::component::Component;

    use super::*;

    fn sample_blocks() -> Vec<BlockState> {
        let mut out = Vec::new();
        for row in 1..=NUM_ROWS {
            for slot in 0..3u8 {
                out.push(BlockState {
                    id: format!("r{row}_{slot}"),
                    row,
                    slot,
                    pos: [0.0, 0.0, f64::from(row) * 0.06],
                    quat: [1.0, 0.0, 0.0, 0.0],
                });
            }
        }
        out
    }

    #[test]
    fn valid_row_and_slot_rules_lock_top_two_rows() {
        let mut game = GameState::new(42, 100, None);
        game.blocks = sample_blocks();

        assert!(game.is_valid_pull(1, Slot::Left));
        assert!(game.is_valid_pull(10, Slot::Right));
        // Top two rows (11 and 12) are locked per Jenga rules.
        assert!(!game.is_valid_pull(11, Slot::Center));
        assert!(!game.is_valid_pull(12, Slot::Left));
        assert!(!game.select_row(0));
        assert!(!game.select_row(11));
        assert!(!game.select_row(12));
        assert!(game.select_row(7));
        assert_eq!(game.selected_row, 7);

        // Removing a block disables that specific slot.
        game.blocks
            .retain(|b| !(b.row == 7 && b.slot == Slot::Center.index()));
        assert!(game.is_valid_pull(7, Slot::Left));
        assert!(!game.is_valid_pull(7, Slot::Center));
        assert!(game.is_valid_pull(7, Slot::Right));
        assert_eq!(game.format_row_slots(7), "L · — · R");
    }

    #[test]
    fn turn_alternation_and_collapse_winner() {
        let mut game = GameState::new(7, 111, Some(222));
        game.blocks = sample_blocks();

        assert_eq!(game.current_player(), 111);
        assert_eq!(game.turn_number, 1);

        // Player 111 pulls Row 4 Left and survives -> Player 222's turn.
        let mut after1 = game.blocks.clone();
        after1.retain(|b| !(b.row == 4 && b.slot == 0));
        game.apply_pull_result(111, 4, Slot::Left, after1, false, 0);
        assert_eq!(game.current_player(), 222);
        assert_eq!(game.turn_number, 2);
        assert_eq!(game.pulls_completed, 1);
        assert_eq!(
            game.status,
            GameStatus::ShowingPull {
                actor: 111,
                row: 4,
                slot: Slot::Left
            }
        );

        game.begin_next_turn();
        assert_eq!(game.status, GameStatus::Playing);

        // Player 222 pulls Row 4 Center and collapses -> Player 111 wins!
        let mut after2 = game.blocks.clone();
        after2.retain(|b| !(b.row == 4 && b.slot == 1));
        game.apply_pull_result(222, 4, Slot::Center, after2, true, 18);
        assert_eq!(
            game.status,
            GameStatus::Collapsed {
                loser: 222,
                winner: Some(111),
                fell_count: 18,
                row: 4,
                slot: Slot::Center,
            }
        );
        assert!(game.is_finished());
    }

    #[test]
    fn rotate_cycles_all_four_angles() {
        let mut game = GameState::new(1, 10, None);
        assert_eq!(game.angle_deg(), 45.0);
        game.rotate();
        assert_eq!(game.angle_deg(), 135.0);
        game.rotate();
        assert_eq!(game.angle_deg(), 225.0);
        game.rotate();
        assert_eq!(game.angle_deg(), 315.0);
        game.rotate();
        assert_eq!(game.angle_deg(), 45.0);
    }

    #[test]
    fn visual_slots_match_camera_left_to_right_and_near_far() {
        let mut game = GameState::new(1, 10, None);
        // 45° (angle_index 0): odd row faces front-left (Left=Far, Right=Near, slots reversed)
        let r5 = game.visual_slots(5);
        assert_eq!(r5[0], (Slot::Right, "Left (Far)", "L"));
        assert_eq!(r5[1], (Slot::Center, "Center", "C"));
        assert_eq!(r5[2], (Slot::Left, "Right (Near)", "R"));
        // 45°: even row faces front-right (Left=Near, Right=Far, slots unreversed)
        let r4 = game.visual_slots(4);
        assert_eq!(r4[0], (Slot::Left, "Left (Near)", "L"));
        assert_eq!(r4[1], (Slot::Center, "Center", "C"));
        assert_eq!(r4[2], (Slot::Right, "Right (Far)", "R"));

        // 135° (angle_index 1): odd flips to Left (Near), even flips to Left (Far)
        game.rotate();
        assert_eq!(game.visual_slots(5)[0], (Slot::Left, "Left (Near)", "L"));
        assert_eq!(game.visual_slots(4)[0], (Slot::Left, "Left (Far)", "L"));
    }

    #[test]
    fn action_ids_round_trip() {
        for action in [
            Action::SelectRow,
            Action::Pull(Slot::Left),
            Action::Pull(Slot::Center),
            Action::Pull(Slot::Right),
            Action::ToggleStyle,
            Action::ToggleDirection,
            Action::Rotate,
            Action::Resign,
            Action::NextTurn,
            Action::NewTower,
        ] {
            let full = action_id(99, action);
            let suffix = full.strip_prefix("games:jenga:").unwrap();
            assert_eq!(parse_action(suffix), Some((99, action)));
        }
        assert_eq!(parse_action("bad:row"), None);
        assert_eq!(parse_action("99:unknown"), None);
    }

    #[test]
    fn v2_cards_never_set_top_level_content_or_embeds() {
        let mut game = GameState::new(55, 100, Some(200));
        game.blocks = sample_blocks();
        game.blocks.retain(|b| !(b.row == 5 && b.slot == 1));

        let draft = tower_card(&game, &[1u8, 2, 3][..]);
        assert!(draft.content.is_none());
        assert!(draft.embeds.is_none());
        assert!(
            draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        assert_eq!(draft.files.len(), 1);
        assert_eq!(draft.files[0].filename, "jenga_tower.png");

        let comps = draft.components.as_ref().unwrap();
        assert_eq!(comps.len(), 1);
        let Component::Container(container) = &comps[0] else {
            panic!("expected top-level Components V2 Container");
        };
        assert_eq!(container.accent_color, Some(Some(ACCENT_PLAYING)));
        assert_eq!(container.components.len(), 6);
        assert!(matches!(container.components[0], Component::TextDisplay(_)));
        assert!(matches!(
            container.components[1],
            Component::MediaGallery(_)
        ));
        assert!(matches!(container.components[2], Component::Separator(_)));

        // Verify row selector lists rows top-to-bottom (10 down to 1) to match the tower image.
        let Component::ActionRow(menu_action_row) = &container.components[3] else {
            panic!("expected ActionRow for row selector");
        };
        let Component::SelectMenu(select) = &menu_action_row.components[0] else {
            panic!("expected SelectMenu for row selector");
        };
        let values: Vec<&str> = select
            .options
            .as_deref()
            .unwrap()
            .iter()
            .map(|o| o.value.as_str())
            .collect();
        assert_eq!(
            values,
            vec!["10", "9", "8", "7", "6", "5", "4", "3", "2", "1"]
        );

        // Verify the pulled center slot button is disabled while Left and Right stay enabled.
        let Component::ActionRow(btn_row) = &container.components[4] else {
            panic!("expected ActionRow for pull buttons");
        };
        assert_eq!(btn_row.components.len(), 3);
        let Component::Button(left_btn) = &btn_row.components[0] else {
            panic!("expected Left button");
        };
        let Component::Button(center_btn) = &btn_row.components[1] else {
            panic!("expected Center button");
        };
        let Component::Button(right_btn) = &btn_row.components[2] else {
            panic!("expected Right button");
        };
        assert!(!left_btn.disabled);
        assert!(center_btn.disabled);
        assert!(!right_btn.disabled);

        // Verify utility row (Steady/Tug toggle, Pull/Push toggle, Rotate, Resign).
        let Component::ActionRow(util_row) = &container.components[5] else {
            panic!("expected ActionRow for utility buttons");
        };
        assert_eq!(util_row.components.len(), 4);

        // Verify temporary locked rendering card has only disabled controls.
        let loading = rendering_card(&game, "Pulling Row 5 · Left…");
        assert!(
            loading
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );

        // Also validate survived, collapse, and resigned V2 cards.
        let survived = pull_survived_card(&game, 100, 5, Slot::Center, vec![4, 5, 6]);
        assert!(survived.content.is_none());
        assert!(survived.embeds.is_none());
        assert!(
            survived
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );

        let collapsed = collapse_card(&game, 200, Some(100), 21, 3, Slot::Right, vec![7, 8]);
        assert!(collapsed.content.is_none());
        assert!(collapsed.embeds.is_none());
        assert!(
            collapsed
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );

        let resigned = resigned_card(&game, 200, Some(100));
        assert!(resigned.content.is_none());
        assert!(resigned.embeds.is_none());
        assert!(
            resigned
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
    }

    #[test]
    fn reset_for_rematch_clears_pulls_by_player_and_move_direction() {
        let mut game = GameState::new(10, 111, Some(222));
        game.blocks = sample_blocks();
        game.toggle_pull_style();
        game.toggle_move_direction();
        assert_eq!(game.move_direction, MoveDirection::Push);

        let after = game.blocks.clone();
        game.apply_pull_result(111, 5, Slot::Center, after.clone(), false, 0);
        game.begin_next_turn();
        game.apply_pull_result(222, 5, Slot::Left, after, false, 0);
        assert_eq!(game.pulls_by_player, [1, 1]);

        game.reset_for_rematch(11, sample_blocks());
        assert_eq!(game.game_id, 11);
        assert_eq!(game.players, vec![222, 111]);
        assert_eq!(game.pulls_completed, 0);
        assert_eq!(game.pulls_by_player, [0, 0]);
        assert_eq!(game.pull_style, PullStyle::Steady);
        assert_eq!(game.move_direction, MoveDirection::Pull);
        assert_eq!(game.status, GameStatus::Playing);
    }

    #[test]
    fn updating_tower_card_preserves_attachment_and_resign_confirm_round_trips() {
        let mut game = GameState::new(15, 111, Some(222));
        game.blocks = sample_blocks();
        let updating = updating_tower_card(&game, "Highlighting Row 5…");
        assert!(updating.keep_files.is_none());
        assert!(updating.files.is_empty());
        let Component::Container(c) = &updating.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        assert!(matches!(c.components[1], Component::MediaGallery(_)));

        let id = action_id(15, Action::ConfirmResign(999));
        let suffix = id.strip_prefix("games:jenga:").unwrap();
        assert_eq!(parse_action(suffix), Some((15, Action::ConfirmResign(999))));
        assert_eq!(parse_action("15:resign_ok:0"), None);
        assert_eq!(
            parse_action("15:resign_no"),
            Some((15, Action::CancelResign))
        );

        let confirm = resign_confirm_card(15, 999, false);
        assert!(
            confirm
                .flags
                .is_some_and(|f| f.contains(MessageFlags::EPHEMERAL))
        );
    }

    #[test]
    fn jammed_pull_preserves_blocks_and_advances_turn_without_scoring() {
        let mut game = GameState::new(77, 111, Some(222));
        let blocks = sample_blocks();
        game.blocks = blocks.clone();

        game.apply_jammed_pull(blocks.clone());
        assert_eq!(game.blocks.len(), blocks.len());
        assert_eq!(game.turn_number, 2);
        assert_eq!(game.current_player(), 222);
        assert_eq!(game.pulls_completed, 0);
        assert_eq!(game.pulls_by_player, [0, 0]);
        assert!(matches!(
            game.status,
            GameStatus::ShowingPull { actor: 111, .. }
        ));

        let jammed_draft = pull_jammed_card(&game, 111, 5, Slot::Center, vec![1, 2, 3]);
        assert!(jammed_draft.content.is_none());
        assert!(jammed_draft.embeds.is_none());
        assert!(
            jammed_draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        assert_eq!(jammed_draft.files.len(), 1);
        assert_eq!(jammed_draft.files[0].filename, "jenga_move.mp4");

        game.begin_next_turn();
        assert_eq!(game.status, GameStatus::Playing);
    }
}
