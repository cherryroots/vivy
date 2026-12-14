//! Pure Discord Components V2 card builders and custom ID helpers for Connect 4.

use twilight_model::channel::message::component::ButtonStyle;

use super::game::{COLS, Difficulty, GameState, GameStatus, Piece};
use crate::util::discord::{
    Draft, button, buttons, emoji, no_pings, v2_container, v2_media, v2_separator, v2_text,
};

pub const ACCENT_RED: u32 = 0xEF4444;
pub const ACCENT_YELLOW: u32 = 0xFACC15;
pub const ACCENT_WON: u32 = 0x22C55E;
pub const ACCENT_DRAW: u32 = 0xF59E0B;
pub const ACCENT_RESIGNED: u32 = 0x6E7681;

/// Interactive button actions routed from `Games::on_component` -> `connect4::on_component`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Drop(usize),
    Join,
    Resign,
    ConfirmResign(u64),
    CancelResign,
    Rematch,
    NextDifficulty,
}

/// Builds the full `custom_id` prefixed with `games:c4:<game_id>:`.
pub fn action_id(game_id: u32, action: Action) -> String {
    match action {
        Action::Drop(col) => format!("games:c4:{game_id}:col:{col}"),
        Action::Join => format!("games:c4:{game_id}:join"),
        Action::Resign => format!("games:c4:{game_id}:resign"),
        Action::ConfirmResign(msg_id) => format!("games:c4:{game_id}:resign_ok:{msg_id}"),
        Action::CancelResign => format!("games:c4:{game_id}:resign_no"),
        Action::Rematch => format!("games:c4:{game_id}:rematch"),
        Action::NextDifficulty => format!("games:c4:{game_id}:diff"),
    }
}

/// Parses the suffix after `games:c4:` into `(game_id, Action)`.
pub fn parse_action(action: &str) -> Option<(u32, Action)> {
    let (id_str, rest) = action.split_once(':')?;
    let game_id = id_str.parse::<u32>().ok()?;
    if let Some(col_str) = rest.strip_prefix("col:") {
        let col = col_str.parse::<usize>().ok()?;
        return (col < COLS).then_some((game_id, Action::Drop(col)));
    }
    if let Some(msg_str) = rest.strip_prefix("resign_ok:") {
        let msg_id = msg_str.parse::<u64>().ok().filter(|&id| id > 0)?;
        return Some((game_id, Action::ConfirmResign(msg_id)));
    }
    let parsed = match rest {
        "join" => Action::Join,
        "resign" => Action::Resign,
        "resign_no" => Action::CancelResign,
        "rematch" => Action::Rematch,
        "diff" => Action::NextDifficulty,
        _ => return None,
    };
    Some((game_id, parsed))
}

/// Next difficulty level in the Easy -> Medium -> Hard -> Easy cycle.
pub fn next_difficulty(current: Difficulty) -> Difficulty {
    match current {
        Difficulty::Easy => Difficulty::Medium,
        Difficulty::Medium => Difficulty::Hard,
        Difficulty::Hard => Difficulty::Easy,
    }
}

/// Whether another human can still claim the 🟡 Yellow seat on an open vs-Vivy table.
pub fn can_join_open_table(game: &GameState) -> bool {
    game.status == GameStatus::Playing
        && game.board.move_count() == 0
        && game.red_player.is_some()
        && game.yellow_player.is_none()
}

fn player_display(game: &GameState, piece: Piece) -> String {
    match game.player_of(piece) {
        Some(uid) => format!("<@{uid}>"),
        None => format!("**{}**", super::super::escape(game.name_of(piece))),
    }
}

/// Renders the live or finished Connect 4 Components V2 card with the attached board PNG.
pub fn board_card(game: &GameState, board_png: Vec<u8>) -> Draft {
    let mode_tag = if game.is_vs_ai() {
        format!("vs Vivy ({})", game.difficulty.label())
    } else {
        "1v1 Duel".to_string()
    };

    let (accent, status_line) = match game.status {
        GameStatus::Playing => {
            let accent = match game.turn {
                Piece::Red => ACCENT_RED,
                Piece::Yellow => ACCENT_YELLOW,
            };
            let turn_who = player_display(game, game.turn);
            (
                accent,
                format!(
                    "{} {turn_who}'s turn — drop a disc in columns **1–7**",
                    game.turn.emoji()
                ),
            )
        }
        GameStatus::Won { winner, .. } => {
            let who = player_display(game, winner);
            (
                ACCENT_WON,
                format!("🏆 {} {who} connected four and won!", winner.emoji()),
            )
        }
        GameStatus::Draw => (
            ACCENT_DRAW,
            "🤝 **Draw!** The board is completely full.".to_string(),
        ),
        GameStatus::Resigned { loser } => {
            let winner = loser.other();
            let loser_who = player_display(game, loser);
            let winner_who = player_display(game, winner);
            (
                ACCENT_RESIGNED,
                format!(
                    "🏳️ {loser_who} resigned — {} {winner_who} wins!",
                    winner.emoji()
                ),
            )
        }
    };

    let header = format!(
        "## 🔴🟡 Connect 4\n\
         {status_line}\n\
         *{mode_tag} · Move {}*",
        game.board.move_count(),
    );

    let mut children = vec![
        v2_text(header),
        v2_media(
            "connect4.png",
            Some(format!(
                "Connect 4 board after {} moves",
                game.board.move_count()
            )),
        ),
        v2_separator(),
    ];

    if game.status == GameStatus::Playing {
        let drop_style = match game.turn {
            Piece::Red => ButtonStyle::Danger,
            Piece::Yellow => ButtonStyle::Primary,
        };
        let row1 = buttons((0..4).map(|col| {
            button(
                action_id(game.game_id, Action::Drop(col)),
                (col + 1).to_string(),
                drop_style,
            )
            .disabled(game.board.is_col_full(col))
        }));
        let mut row2_btns: Vec<_> = (4..7)
            .map(|col| {
                button(
                    action_id(game.game_id, Action::Drop(col)),
                    (col + 1).to_string(),
                    drop_style,
                )
                .disabled(game.board.is_col_full(col))
            })
            .collect();
        row2_btns.push(
            button(
                action_id(game.game_id, Action::Resign),
                "Resign",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🏳️")),
        );
        if can_join_open_table(game) {
            row2_btns.push(
                button(
                    action_id(game.game_id, Action::Join),
                    "Join as 🟡",
                    ButtonStyle::Success,
                )
                .emoji(emoji("🤝")),
            );
        }
        children.push(row1);
        children.push(buttons(row2_btns));
    } else {
        let mut end_row = vec![
            button(
                action_id(game.game_id, Action::Rematch),
                "Rematch (Swap First)",
                ButtonStyle::Success,
            )
            .emoji(emoji("🔄")),
        ];
        if game.is_vs_ai() {
            let next = next_difficulty(game.difficulty);
            end_row.push(
                button(
                    action_id(game.game_id, Action::NextDifficulty),
                    format!("Difficulty: {}", next.label()),
                    ButtonStyle::Secondary,
                )
                .emoji(emoji("🎚️")),
            );
        }
        children.push(buttons(end_row));
    }

    Draft::new()
        .v2()
        .components(vec![v2_container(Some(accent), children)])
        .allowed_mentions(no_pings())
        .remove_all_files()
        .file("connect4.png", board_png)
}

/// Ephemeral 2-step confirmation shown when a player or admin clicks Resign on Connect 4.
pub fn resign_confirm_card(game_id: u32, board_msg_id: u64, is_admin_cancel: bool) -> Draft {
    let (prompt, label) = if is_admin_cancel {
        (
            "🛑 **Cancel and void this Connect 4 game?**\n-# Voided matches are not counted on the leaderboard.",
            "Confirm Cancel",
        )
    } else {
        (
            "🏳️ **Are you sure you want to resign this Connect 4 match?**",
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
        .ephemeral()
}

/// Renders the Components V2 card when a non-player admin cancels/voids a Connect 4 match.
pub fn cancelled_card(game: &GameState, board_png: Vec<u8>, admin_id: u64) -> Draft {
    let mode_tag = if game.is_vs_ai() {
        format!("vs Vivy ({})", game.difficulty.label())
    } else {
        "1v1 Duel".to_string()
    };

    let header = format!(
        "## 🔴🟡 Connect 4\n\
         🛑 Cancelled by <@{admin_id}> *(voided — not counted on the leaderboard)*.\n\
         *{mode_tag} · Move {}*",
        game.board.move_count(),
    );

    let children = vec![
        v2_text(header),
        v2_media(
            "connect4.png",
            Some(format!(
                "Connect 4 board after {} moves (cancelled)",
                game.board.move_count()
            )),
        ),
        v2_separator(),
        buttons([button(
            action_id(game.game_id, Action::Rematch),
            "Rematch (Swap First)",
            ButtonStyle::Success,
        )
        .emoji(emoji("🔄"))]),
    ];

    Draft::new()
        .v2()
        .components(vec![v2_container(Some(ACCENT_RESIGNED), children)])
        .allowed_mentions(no_pings())
        .remove_all_files()
        .file("connect4.png", board_png)
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;
    use twilight_model::channel::message::component::Component;

    use super::*;
    use crate::features::games::connect4::game::Difficulty;

    #[test]
    fn action_ids_round_trip_and_reject_out_of_bounds() {
        for col in 0..COLS {
            let full = action_id(77, Action::Drop(col));
            let suffix = full.strip_prefix("games:c4:").unwrap();
            assert_eq!(parse_action(suffix), Some((77, Action::Drop(col))));
        }
        assert_eq!(parse_action("77:col:7"), None);
        assert_eq!(parse_action("77:join"), Some((77, Action::Join)));
        assert_eq!(parse_action("77:resign"), Some((77, Action::Resign)));
        assert_eq!(
            parse_action("77:resign_ok:555"),
            Some((77, Action::ConfirmResign(555)))
        );
        assert_eq!(parse_action("77:resign_ok:0"), None);
        assert_eq!(
            parse_action("77:resign_no"),
            Some((77, Action::CancelResign))
        );
        assert_eq!(parse_action("77:rematch"), Some((77, Action::Rematch)));
        assert_eq!(parse_action("77:diff"), Some((77, Action::NextDifficulty)));
        assert_eq!(parse_action("bad:resign"), None);
    }

    #[test]
    fn open_table_offers_join_and_finished_ai_offers_difficulty_stepper() {
        let mut game = GameState::new(
            12,
            Some(100),
            "Cherry".into(),
            None,
            "Vivy".into(),
            Difficulty::Medium,
        );
        assert!(can_join_open_table(&game));
        let open_draft = board_card(&game, vec![1, 2, 3]);
        let open_json = serde_json::to_value(open_draft.components.unwrap()).unwrap();
        let row2 = open_json[0]["components"][4]["components"]
            .as_array()
            .unwrap();
        assert_eq!(row2.len(), 5);
        assert_eq!(row2[4]["label"], "Join as 🟡");

        game.resign(Piece::Red);
        assert!(!can_join_open_table(&game));
        let done_draft = board_card(&game, vec![1, 2, 3]);
        let done_json = serde_json::to_value(done_draft.components.unwrap()).unwrap();
        let end_row = done_json[0]["components"][3]["components"]
            .as_array()
            .unwrap();
        assert_eq!(end_row.len(), 2);
        assert_eq!(end_row[1]["label"], "Difficulty: Hard");
    }

    #[test]
    fn v2_cards_satisfy_invariants_and_disable_full_columns() {
        let mut game = GameState::new(
            9,
            Some(100),
            "Cherry".into(),
            Some(200),
            "Friend".into(),
            Difficulty::Medium,
        );
        // Fill column 0 completely without winning (alternating R/Y).
        for _ in 0..6 {
            game.play_column(0);
        }
        let draft = board_card(&game, vec![1, 2, 3]);
        assert!(draft.content.is_none());
        assert!(draft.embeds.is_none());
        assert!(
            draft
                .flags
                .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
        );
        assert_eq!(draft.files.len(), 1);
        assert_eq!(draft.files[0].filename, "connect4.png");

        let Component::Container(container) = &draft.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        let Component::ActionRow(row1) = &container.components[3] else {
            panic!("expected row1");
        };
        let Component::Button(col0_btn) = &row1.components[0] else {
            panic!("expected button");
        };
        assert!(col0_btn.disabled, "full column 0 should be disabled");
    }
}
