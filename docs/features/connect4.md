# Connect 4

Play classic 7×6 Connect 4 right inside Discord using **Discord Components V2** and a crisp 2× retina SVG-to-PNG board renderer.

## Commands

- `/games connect4` — start a solo match against Vivy (Medium difficulty by default).
- `/games connect4 difficulty:Hard` — challenge Vivy on Easy, Medium, or Hard.
- `/games connect4 opponent:@someone` — challenge another server member to a turn-based 1v1 duel.
- `/games leaderboard game:Connect 4 [member]` — view the server's Connect 4 leaderboard or a member's W/L/D record (including PvP vs Vivy wins).
- `/games resetleaderboard game:Connect 4` — reset the server's Connect 4 leaderboard (admins only).

One active Connect 4 match is tracked per channel; running `/games connect4` starts a fresh board, and finished games can be restarted in-place with **🔄 Rematch (Swap First)**.

## How it works

1. **Interactive Components V2 Card**: Each turn renders a single accent-colored card (`IS_COMPONENTS_V2`) containing:
   - Turn banner, active player, mode tag (`vs Vivy (<difficulty>)` or `1v1 Duel`), and move counter.
   - A 1080×1068 (2× retina) board PNG rendered via `resvg` (`src/util/svg.rs`) with player turn pills, column headers `1`–`7`, glossy red and yellow discs, a white last-move highlight ring, and a glowing connecting line across any winning four-in-a-row.
   - One-click column buttons (`1`–`4` on row 1, `5`–`7` + `🏳️ Resign` on row 2). Full columns disable automatically.
   - When a match finishes (win, draw, or resignation), the controls swap to **🔄 Rematch (Swap First)**, which swaps who plays Red (first) — if Vivy becomes Red, she immediately plays her opening move.
2. **Built-in Rust AI (`src/features/games/connect4/game.rs`)**:
   - Uses a zero-cost, in-process negamax + alpha-beta search with center-column move ordering and immediate win/block checks (no LLM API calls).
   - **Easy**: depth 2 with occasional playful non-fatal suboptimal moves (still takes immediate wins).
   - **Medium**: depth 4 tactical play.
   - **Hard**: depth 6 strong play with full tactical lookahead.
3. **Configuration**:
   - Lives under the shared `[features.games]` gate in `config.toml`; no extra settings or external runtimes are required.
