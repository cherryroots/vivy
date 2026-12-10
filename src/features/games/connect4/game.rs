//! Pure Connect 4 rules, state machine, and built-in alpha-beta AI opponent.
//! Nothing here talks to Discord or touches disk.

pub const COLS: usize = 7;
pub const ROWS: usize = 6;

/// Center-first column order makes alpha-beta pruning cut branches much earlier.
const COL_ORDER: [usize; COLS] = [3, 2, 4, 1, 5, 0, 6];

/// A disc color on the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Piece {
    Red,
    Yellow,
}

impl Piece {
    pub fn other(self) -> Self {
        match self {
            Piece::Red => Piece::Yellow,
            Piece::Yellow => Piece::Red,
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            Piece::Red => "🔴",
            Piece::Yellow => "🟡",
        }
    }
}

/// Difficulty level when playing solo against Vivy's built-in engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Difficulty {
    Easy,
    #[default]
    Medium,
    Hard,
}

impl Difficulty {
    pub fn label(self) -> &'static str {
        match self {
            Difficulty::Easy => "Easy",
            Difficulty::Medium => "Medium",
            Difficulty::Hard => "Hard",
        }
    }

    fn depth(self) -> u8 {
        match self {
            Difficulty::Easy => 2,
            Difficulty::Medium => 5,
            Difficulty::Hard => 7,
        }
    }
}

/// 7×6 Connect 4 board. Row 0 is the bottom row; row 5 is the top row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    cells: [[Option<Piece>; COLS]; ROWS],
    moves: usize,
}

impl Default for Board {
    fn default() -> Self {
        Self::new()
    }
}

impl Board {
    pub fn new() -> Self {
        Self {
            cells: [[None; COLS]; ROWS],
            moves: 0,
        }
    }

    pub fn get(&self, row: usize, col: usize) -> Option<Piece> {
        self.cells.get(row).and_then(|r| r.get(col)).copied()?
    }

    pub fn move_count(&self) -> usize {
        self.moves
    }

    pub fn is_col_full(&self, col: usize) -> bool {
        col >= COLS || self.cells[ROWS - 1][col].is_some()
    }

    pub fn is_full(&self) -> bool {
        self.moves >= ROWS * COLS
    }

    /// Drops `piece` into `col`, returning its landing `(row, col)` or `None` if full/out of bounds.
    pub fn drop(&mut self, col: usize, piece: Piece) -> Option<(usize, usize)> {
        if col >= COLS {
            return None;
        }
        for row in 0..ROWS {
            if self.cells[row][col].is_none() {
                self.cells[row][col] = Some(piece);
                self.moves += 1;
                return Some((row, col));
            }
        }
        None
    }

    fn undo(&mut self, row: usize, col: usize) {
        self.cells[row][col] = None;
        self.moves -= 1;
    }

    /// Returns the winning 4 coordinates if `piece` has 4 in a row, else `None`.
    pub fn winning_line(&self, piece: Piece) -> Option<[(usize, usize); 4]> {
        const DIRS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (1, -1)];
        for r in 0..ROWS {
            for c in 0..COLS {
                if self.cells[r][c] != Some(piece) {
                    continue;
                }
                for (dr, dc) in DIRS {
                    let end_r = r as isize + dr * 3;
                    let end_c = c as isize + dc * 3;
                    if !(0..ROWS as isize).contains(&end_r) || !(0..COLS as isize).contains(&end_c)
                    {
                        continue;
                    }
                    let mut line = [(0, 0); 4];
                    let mut ok = true;
                    for (step, slot) in line.iter_mut().enumerate() {
                        let nr = (r as isize + dr * step as isize) as usize;
                        let nc = (c as isize + dc * step as isize) as usize;
                        if self.cells[nr][nc] != Some(piece) {
                            ok = false;
                            break;
                        }
                        *slot = (nr, nc);
                    }
                    if ok {
                        return Some(line);
                    }
                }
            }
        }
        None
    }

    /// Picks the best legal column for `ai_piece` at `difficulty`.
    pub fn choose_ai_move(&self, ai_piece: Piece, difficulty: Difficulty) -> Option<usize> {
        let valid: Vec<usize> = COL_ORDER
            .into_iter()
            .filter(|&c| !self.is_col_full(c))
            .collect();
        if valid.is_empty() {
            return None;
        }
        if valid.len() == 1 {
            return Some(valid[0]);
        }

        // Always take an immediate winning drop.
        for &col in &valid {
            let mut next = self.clone();
            if next.drop(col, ai_piece).is_some() && next.winning_line(ai_piece).is_some() {
                return Some(col);
            }
        }

        // Block an immediate opponent win (Easy occasionally misses non-obvious traps,
        // Medium & Hard always block).
        let opp = ai_piece.other();
        for &col in &valid {
            let mut next = self.clone();
            if next.drop(col, opp).is_some() && next.winning_line(opp).is_some() {
                if difficulty != Difficulty::Easy || fastrand::u8(0..100) < 75 {
                    return Some(col);
                }
                break;
            }
        }

        // On Easy, occasionally play a random valid column near center to keep it approachable.
        if difficulty == Difficulty::Easy && fastrand::u8(0..100) < 35 {
            return Some(valid[fastrand::usize(..valid.len())]);
        }

        let depth = difficulty.depth();
        let mut board = self.clone();
        let mut best_score = i32::MIN + 1;
        let mut best_cols = Vec::new();

        for &col in &valid {
            let Some((row, _)) = board.drop(col, ai_piece) else {
                continue;
            };
            let score = -negamax(&mut board, depth - 1, -100_000, 100_000, opp);
            board.undo(row, col);

            if score > best_score {
                best_score = score;
                best_cols.clear();
                best_cols.push(col);
            } else if score == best_score {
                best_cols.push(col);
            }
        }

        if best_cols.is_empty() {
            Some(valid[0])
        } else {
            Some(best_cols[fastrand::usize(..best_cols.len())])
        }
    }
}

const WIN_SCORE: i32 = 10_000;

fn negamax(board: &mut Board, depth: u8, mut alpha: i32, beta: i32, player: Piece) -> i32 {
    if board.winning_line(player.other()).is_some() {
        // Prefer faster wins and slower losses.
        return -(WIN_SCORE + i32::from(depth) * 10);
    }
    if board.is_full() {
        return 0;
    }
    if depth == 0 {
        return evaluate(board, player);
    }

    let mut best = i32::MIN + 1;
    for col in COL_ORDER {
        let Some((row, _)) = board.drop(col, player) else {
            continue;
        };
        let score = -negamax(board, depth - 1, -beta, -alpha, player.other());
        board.undo(row, col);

        if score > best {
            best = score;
        }
        if best > alpha {
            alpha = best;
        }
        if alpha >= beta {
            break;
        }
    }
    best
}

fn evaluate(board: &Board, player: Piece) -> i32 {
    let opp = player.other();
    let mut score = 0i32;

    // Strong center-column preference.
    for r in 0..ROWS {
        match board.cells[r][COLS / 2] {
            Some(p) if p == player => score += 4,
            Some(p) if p == opp => score -= 4,
            _ => {}
        }
    }

    // Score every 4-cell window (horizontal, vertical, both diagonals).
    const DIRS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (1, -1)];
    for r in 0..ROWS {
        for c in 0..COLS {
            for (dr, dc) in DIRS {
                let end_r = r as isize + dr * 3;
                let end_c = c as isize + dc * 3;
                if !(0..ROWS as isize).contains(&end_r) || !(0..COLS as isize).contains(&end_c) {
                    continue;
                }
                let mut mine = 0u8;
                let mut theirs = 0u8;
                for step in 0..4isize {
                    let nr = (r as isize + dr * step) as usize;
                    let nc = (c as isize + dc * step) as usize;
                    match board.cells[nr][nc] {
                        Some(p) if p == player => mine += 1,
                        Some(p) if p == opp => theirs += 1,
                        _ => {}
                    }
                }
                if theirs == 0 {
                    score += match mine {
                        2 => 3,
                        3 => 14,
                        4 => 500,
                        _ => 0,
                    };
                } else if mine == 0 {
                    score -= match theirs {
                        2 => 3,
                        3 => 16,
                        4 => 500,
                        _ => 0,
                    };
                }
            }
        }
    }
    score
}

/// Lifecycle state of one Connect 4 match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameStatus {
    Playing,
    Won {
        winner: Piece,
        line: [(usize, usize); 4],
    },
    Draw,
    Resigned {
        loser: Piece,
    },
}

/// Full in-memory state for one channel's Connect 4 match.
#[derive(Debug, Clone)]
pub struct GameState {
    pub game_id: u32,
    /// `None` means Vivy's AI plays that color.
    pub red_player: Option<u64>,
    pub yellow_player: Option<u64>,
    pub red_name: String,
    pub yellow_name: String,
    pub difficulty: Difficulty,
    pub board: Board,
    pub turn: Piece,
    pub last_move: Option<(usize, usize)>,
    pub status: GameStatus,
}

impl GameState {
    pub fn new(
        game_id: u32,
        red_player: Option<u64>,
        red_name: String,
        yellow_player: Option<u64>,
        yellow_name: String,
        difficulty: Difficulty,
    ) -> Self {
        Self {
            game_id,
            red_player,
            yellow_player,
            red_name,
            yellow_name,
            difficulty,
            board: Board::new(),
            turn: Piece::Red,
            last_move: None,
            status: GameStatus::Playing,
        }
    }

    pub fn is_vs_ai(&self) -> bool {
        self.red_player.is_none() || self.yellow_player.is_none()
    }

    pub fn is_finished(&self) -> bool {
        self.status != GameStatus::Playing
    }

    pub fn player_of(&self, piece: Piece) -> Option<u64> {
        match piece {
            Piece::Red => self.red_player,
            Piece::Yellow => self.yellow_player,
        }
    }

    pub fn name_of(&self, piece: Piece) -> &str {
        match piece {
            Piece::Red => &self.red_name,
            Piece::Yellow => &self.yellow_name,
        }
    }

    pub fn piece_of_user(&self, user_id: u64) -> Option<Piece> {
        if self.red_player == Some(user_id) {
            Some(Piece::Red)
        } else if self.yellow_player == Some(user_id) {
            Some(Piece::Yellow)
        } else {
            None
        }
    }

    pub fn is_ai_turn(&self) -> bool {
        self.status == GameStatus::Playing && self.player_of(self.turn).is_none()
    }

    /// Plays `col` for `self.turn`, advancing turn or ending the game on win/draw.
    pub fn play_column(&mut self, col: usize) -> Option<(usize, usize)> {
        if self.status != GameStatus::Playing {
            return None;
        }
        let piece = self.turn;
        let landed = self.board.drop(col, piece)?;
        self.last_move = Some(landed);
        if let Some(line) = self.board.winning_line(piece) {
            self.status = GameStatus::Won {
                winner: piece,
                line,
            };
        } else if self.board.is_full() {
            self.status = GameStatus::Draw;
        } else {
            self.turn = piece.other();
        }
        Some(landed)
    }

    /// Plays one AI turn if it is currently Vivy's turn.
    pub fn play_ai_turn(&mut self) -> Option<(usize, usize)> {
        if !self.is_ai_turn() {
            return None;
        }
        let col = self.board.choose_ai_move(self.turn, self.difficulty)?;
        self.play_column(col)
    }

    pub fn resign(&mut self, loser: Piece) {
        if self.status == GameStatus::Playing {
            self.status = GameStatus::Resigned { loser };
        }
    }

    /// Starts a fresh rematch with Red and Yellow swapped so both sides get first move.
    pub fn rematch(&self, new_game_id: u32) -> Self {
        Self::new(
            new_game_id,
            self.yellow_player,
            self.yellow_name.clone(),
            self.red_player,
            self.red_name.clone(),
            self.difficulty,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_horizontal_vertical_and_diagonal_wins() {
        // Horizontal
        let mut b = Board::new();
        for c in 1..5 {
            b.drop(c, Piece::Red);
        }
        assert_eq!(
            b.winning_line(Piece::Red),
            Some([(0, 1), (0, 2), (0, 3), (0, 4)])
        );

        // Vertical
        let mut b = Board::new();
        for _ in 0..4 {
            b.drop(3, Piece::Yellow);
        }
        assert_eq!(
            b.winning_line(Piece::Yellow),
            Some([(0, 3), (1, 3), (2, 3), (3, 3)])
        );

        // Diagonal up-right
        let mut b = Board::new();
        b.drop(0, Piece::Red);
        b.drop(1, Piece::Yellow);
        b.drop(1, Piece::Red);
        b.drop(2, Piece::Yellow);
        b.drop(2, Piece::Yellow);
        b.drop(2, Piece::Red);
        b.drop(3, Piece::Yellow);
        b.drop(3, Piece::Yellow);
        b.drop(3, Piece::Yellow);
        b.drop(3, Piece::Red);
        assert_eq!(
            b.winning_line(Piece::Red),
            Some([(0, 0), (1, 1), (2, 2), (3, 3)])
        );
    }

    #[test]
    fn ai_takes_winning_move_and_blocks_opponent() {
        // AI has 3 in a row and must win immediately on col 3.
        let mut b = Board::new();
        b.drop(0, Piece::Yellow);
        b.drop(1, Piece::Yellow);
        b.drop(2, Piece::Yellow);
        assert_eq!(b.choose_ai_move(Piece::Yellow, Difficulty::Medium), Some(3));

        // Opponent has 3 in a row and AI must block on col 3.
        let mut b = Board::new();
        b.drop(0, Piece::Red);
        b.drop(1, Piece::Red);
        b.drop(2, Piece::Red);
        assert_eq!(b.choose_ai_move(Piece::Yellow, Difficulty::Medium), Some(3));
        assert_eq!(b.choose_ai_move(Piece::Yellow, Difficulty::Hard), Some(3));
    }

    #[test]
    fn rematch_swaps_colors_and_ai_moves_first_when_red() {
        let g1 = GameState::new(
            1,
            Some(10),
            "Cherry".into(),
            None,
            "Vivy".into(),
            Difficulty::Medium,
        );
        let mut g2 = g1.rematch(2);
        assert_eq!(g2.red_player, None);
        assert_eq!(g2.yellow_player, Some(10));
        assert!(g2.is_ai_turn());
        let landed = g2.play_ai_turn().unwrap();
        assert_eq!(landed.0, 0);
        assert_eq!(g2.turn, Piece::Yellow);
    }
}
