//! Crisp SVG→PNG Connect 4 board renderer using `crate::util::svg::to_png` (2× retina).

use std::fmt::Write as _;

use super::game::{COLS, GameState, GameStatus, Piece, ROWS};
use crate::util::svg;

const WIDTH: f32 = 540.0;
const HEIGHT: f32 = 534.0;

const BOARD_X: f32 = 34.0;
const BOARD_Y: f32 = 104.0;
const CELL: f32 = 64.0;
const BOARD_PAD: f32 = 12.0;
const BOARD_W: f32 = COLS as f32 * CELL + BOARD_PAD * 2.0;
const BOARD_H: f32 = ROWS as f32 * CELL + BOARD_PAD * 2.0;
const DISC_R: f32 = 24.5;

/// Renders the current Connect 4 board as a crisp 2× retina PNG.
pub fn render_board_png(state: &GameState) -> anyhow::Result<Vec<u8>> {
    svg::to_png(|| build_svg(state))
}

fn cell_center(row: usize, col: usize) -> (f32, f32) {
    // Row 0 is at the bottom of the board, Row 5 at the top.
    let cx = BOARD_X + BOARD_PAD + (col as f32 + 0.5) * CELL;
    let visual_row = (ROWS - 1 - row) as f32;
    let cy = BOARD_Y + BOARD_PAD + (visual_row + 0.5) * CELL;
    (cx, cy)
}

fn short_name(name: &str, max_chars: usize) -> String {
    let trimmed = name.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

pub fn build_svg(state: &GameState) -> String {
    let mut s = String::with_capacity(8192);
    let _ = writeln!(
        s,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}" viewBox="0 0 {WIDTH} {HEIGHT}" font-family="Inter, sans-serif">"##
    );

    // Gradients for board frame & glossy discs
    let _ = writeln!(
        s,
        r##"<defs>
  <linearGradient id="bg" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0%" stop-color="#1b1d24"/>
    <stop offset="100%" stop-color="#13151b"/>
  </linearGradient>
  <linearGradient id="frame" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0%" stop-color="#2563eb"/>
    <stop offset="55%" stop-color="#1d4ed8"/>
    <stop offset="100%" stop-color="#1e40af"/>
  </linearGradient>
  <radialGradient id="redDisc" cx="35%" cy="30%" r="70%">
    <stop offset="0%" stop-color="#ff7878"/>
    <stop offset="45%" stop-color="#ef4444"/>
    <stop offset="100%" stop-color="#b91c1c"/>
  </radialGradient>
  <radialGradient id="yelDisc" cx="35%" cy="30%" r="70%">
    <stop offset="0%" stop-color="#fef08a"/>
    <stop offset="48%" stop-color="#facc15"/>
    <stop offset="100%" stop-color="#ca8a04"/>
  </radialGradient>
  <radialGradient id="slotHole" cx="50%" cy="60%" r="60%">
    <stop offset="0%" stop-color="#161820"/>
    <stop offset="100%" stop-color="#0f1117"/>
  </radialGradient>
</defs>"##
    );

    // Outer dark rounded card background
    let _ = writeln!(
        s,
        r##"<rect x="0" y="0" width="{WIDTH}" height="{HEIGHT}" rx="18" fill="url(#bg)"/>"##
    );

    // Player header pills (Red left, Yellow right)
    let red_active = state.status == GameStatus::Playing && state.turn == Piece::Red;
    let yel_active = state.status == GameStatus::Playing && state.turn == Piece::Yellow;
    let red_won = matches!(
        state.status,
        GameStatus::Won {
            winner: Piece::Red,
            ..
        }
    ) || matches!(
        state.status,
        GameStatus::Resigned {
            loser: Piece::Yellow
        }
    );
    let yel_won = matches!(
        state.status,
        GameStatus::Won {
            winner: Piece::Yellow,
            ..
        }
    ) || matches!(state.status, GameStatus::Resigned { loser: Piece::Red });

    draw_player_pill(
        &mut s,
        34.0,
        18.0,
        214.0,
        46.0,
        Piece::Red,
        &short_name(&state.red_name, 15),
        red_active,
        red_won,
    );
    let _ = writeln!(
        s,
        r##"<text x="{cx}" y="47" text-anchor="middle" font-size="14" font-weight="700" fill="#6b7280">VS</text>"##,
        cx = WIDTH / 2.0
    );
    draw_player_pill(
        &mut s,
        WIDTH - 34.0 - 214.0,
        18.0,
        214.0,
        46.0,
        Piece::Yellow,
        &short_name(&state.yellow_name, 15),
        yel_active,
        yel_won,
    );

    // Column numbers 1..=7 above the frame
    for col in 0..COLS {
        let (cx, _) = cell_center(ROWS - 1, col);
        let full = state.board.is_col_full(col);
        let col_fill = if full || state.is_finished() {
            "#4b5563"
        } else {
            "#e5e7eb"
        };
        let badge_fill = if full || state.is_finished() {
            "#1c1f27"
        } else {
            "#272b36"
        };
        let _ = writeln!(
            s,
            r##"<rect x="{x:.1}" y="73" width="28" height="22" rx="6" fill="{badge_fill}"/>
<text x="{cx:.1}" y="89" text-anchor="middle" font-size="13" font-weight="700" fill="{col_fill}">{num}</text>"##,
            x = cx - 14.0,
            num = col + 1
        );
    }

    // Subtle tabletop stand feet under the board
    let foot_y = BOARD_Y + BOARD_H - 6.0;
    let _ = writeln!(
        s,
        r##"<rect x="{lx:.1}" y="{foot_y:.1}" width="26" height="18" rx="6" fill="#172554"/>
<rect x="{rx:.1}" y="{foot_y:.1}" width="26" height="18" rx="6" fill="#172554"/>
<rect x="{bx:.1}" y="{by:.1}" width="{bw:.1}" height="{bh:.1}" rx="18" fill="#0b0d12" opacity="0.55"/>
<rect x="{BOARD_X:.1}" y="{BOARD_Y:.1}" width="{BOARD_W:.1}" height="{BOARD_H:.1}" rx="16" fill="url(#frame)" stroke="#60a5fa" stroke-opacity="0.35" stroke-width="2"/>"##,
        lx = BOARD_X + 18.0,
        rx = BOARD_X + BOARD_W - 44.0,
        bx = BOARD_X + 2.0,
        by = BOARD_Y + 5.0,
        bw = BOARD_W,
        bh = BOARD_H,
    );

    let winning_line = match state.status {
        GameStatus::Won { line, .. } => Some(line),
        _ => None,
    };

    // Draw all 42 slots and discs
    for row in 0..ROWS {
        for col in 0..COLS {
            let (cx, cy) = cell_center(row, col);
            // Recessed hole border + inner hole
            let _ = writeln!(
                s,
                r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="{ro:.1}" fill="#172554" opacity="0.65"/>
<circle cx="{cx:.1}" cy="{cy:.1}" r="{DISC_R:.1}" fill="url(#slotHole)"/>"##,
                ro = DISC_R + 2.5,
            );

            if let Some(piece) = state.board.get(row, col) {
                let (grad, inner_ring) = match piece {
                    Piece::Red => ("url(#redDisc)", "#991b1b"),
                    Piece::Yellow => ("url(#yelDisc)", "#a16207"),
                };
                let _ = writeln!(
                    s,
                    r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="{r:.1}" fill="{grad}"/>
<circle cx="{cx:.1}" cy="{cy:.1}" r="{ri:.1}" fill="none" stroke="{inner_ring}" stroke-opacity="0.45" stroke-width="2"/>"##,
                    r = DISC_R - 0.8,
                    ri = DISC_R - 6.5,
                );

                // Highlight ring on the most recent drop (when game is still playing or draw)
                if winning_line.is_none() && state.last_move == Some((row, col)) {
                    let _ = writeln!(
                        s,
                        r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="{rm:.1}" fill="none" stroke="#ffffff" stroke-width="3" stroke-opacity="0.92"/>"##,
                        rm = DISC_R - 0.5,
                    );
                }
            }
        }
    }

    // Winning 4-in-a-row connecting bar + bright glowing rings
    if let Some(line) = winning_line {
        let (x1, y1) = cell_center(line[0].0, line[0].1);
        let (x2, y2) = cell_center(line[3].0, line[3].1);
        let _ = writeln!(
            s,
            r##"<line x1="{x1:.1}" y1="{y1:.1}" x2="{x2:.1}" y2="{y2:.1}" stroke="#ffffff" stroke-width="7" stroke-linecap="round" stroke-opacity="0.88"/>"##
        );
        for &(r, c) in &line {
            let (cx, cy) = cell_center(r, c);
            let _ = writeln!(
                s,
                r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="{rw:.1}" fill="none" stroke="#ffffff" stroke-width="3.5"/>"##,
                rw = DISC_R + 1.0,
            );
        }
    }

    let _ = writeln!(s, "</svg>");
    s
}

#[allow(clippy::too_many_arguments)]
fn draw_player_pill(
    s: &mut String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    piece: Piece,
    name: &str,
    active: bool,
    won: bool,
) {
    let accent = match piece {
        Piece::Red => "#ef4444",
        Piece::Yellow => "#facc15",
    };
    let (fill, stroke, stroke_w) = if won {
        ("#14532d", "#4ade80", 2.2)
    } else if active {
        ("#252936", accent, 2.2)
    } else {
        ("#1c1f29", "#2e3342", 1.2)
    };
    let cy = y + h / 2.0;
    let disc_x = x + 22.0;
    let text_x = x + 42.0;
    let name_color = if active || won { "#f8fafc" } else { "#9ca3af" };
    let disc_fill = match piece {
        Piece::Red => "url(#redDisc)",
        Piece::Yellow => "url(#yelDisc)",
    };

    let _ = writeln!(
        s,
        r##"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="12" fill="{fill}" stroke="{stroke}" stroke-width="{stroke_w}"/>
<circle cx="{disc_x:.1}" cy="{cy:.1}" r="11" fill="{disc_fill}"/>
<text x="{text_x:.1}" y="{ty:.1}" font-size="15" font-weight="700" fill="{name_color}">{label}</text>"##,
        ty = cy + 5.5,
        label = svg::markup(name),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::games::connect4::game::Difficulty;

    #[test]
    fn renders_valid_png_for_playing_and_won_boards() {
        let mut g = GameState::new(
            1,
            Some(10),
            "Cherry".into(),
            None,
            "Vivy".into(),
            Difficulty::Medium,
        );
        g.play_column(3);
        g.play_column(2);
        g.play_column(3);
        g.play_column(2);
        g.play_column(3);
        g.play_column(2);
        g.play_column(3);
        assert!(matches!(
            g.status,
            GameStatus::Won {
                winner: Piece::Red,
                ..
            }
        ));
        let png = render_board_png(&g).expect("render png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 2000);
    }
}
