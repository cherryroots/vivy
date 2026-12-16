# 3D Physics Jenga

Play a real-physics 12-layer (36-block) wooden Jenga tower right inside Discord using MuJoCo and **Discord Components V2**.

## Commands

- `/games jenga` — start a solo practice tower in the current channel (anyone else can click **🤝 Join as Player 2** on an active solo tower to turn it into a 1v1 duel).
- `/games jenga opponent:@someone` — challenge another server member to a turn-based 1v1 duel.
- `/games leaderboard [game:Jenga] [member]` — view the server's Jenga leaderboard (duel wins, completed pulls, best tower, collapses) or a member's record. Admins see an admin-only **🗑️ Reset** row on the card; **👤 My Stats** replies ephemerally without clobbering the public board.

Only one active tower can stand in a channel at a time; finished games (collapsed or resigned) can be replaced immediately or restarted in-place with **🧱 New Tower** (by either player or an admin), and finished towers publish `BotEvent::GameFinished` into `/memories/server/game-highlights.md`. All Jenga cards set `allowed_mentions(no_pings())`, and **🔄 Rotate** and **➡️ Next Turn** are locked to the active player whose turn it is.

## How it works

1. **Interactive Components V2 Card**: Each turn renders a single accent-colored card (`IS_COMPONENTS_V2`) containing:
   - Turn banner, active player, selected row, and remaining block count.
   - A 640×480 3D tower preview PNG with gold highlighting on the selected row and row-number badges (`1`–`12`) projected beside the tower.
   - A **Row Select Menu** (`Row 1`–`Row 10`, showing remaining slots such as `L · — · R`; top rows 11–12 are locked per Jenga rules).
   - **⬅️ Pull Left**, **⬆️ Pull Center**, **➡️ Pull Right** (pulled slots disable automatically), **🔄 Rotate** (cycles 45° / 135° / 225° / 315°), and **🏳️ Resign**.
2. **Real 3D MuJoCo Physics (`scripts/mujoco_jenga.py`)**:
   - Every remaining block's exact 3D position and quaternion (`pos`, `quat`) persists in memory from turn to turn.
   - Pulling a block physically slides it along its long axis with realistic wood-on-wood friction against neighboring layers, removes it once clear, and simulates ~2.3 seconds of settle physics.
   - The move is rendered to a 640×480@30fps H.264 MP4 (`libx264`, `yuv420p`, `+faststart`) and embedded directly in the Components V2 card.
   - If the tower holds, **➡️ Next Turn** swaps to the pre-rendered labeled preview for the next player. If blocks tumble, the collapse MP4 plays with the winner callout and a **🧱 New Tower** rematch button.

## Configuration

Settings live under `[features.games.jenga]` in `config.toml`:

- `python` (optional): path to the Python binary with `mujoco`, `numpy`, and `pillow` installed. Falls back to `VIVY_MUJOCO_PYTHON`, then `python3`.
- `timeout_secs` (default `60`): maximum seconds allowed per MuJoCo render call.

On Linux servers without a GPU, `scripts/mujoco_jenga.py` automatically sets `MUJOCO_GL=osmesa` before importing `mujoco`.
