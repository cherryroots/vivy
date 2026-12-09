# 3D MuJoCo Pachinko (`/games pachinko`)

An interactive 3D Japanese arcade pachinko board powered by [MuJoCo](https://mujoco.org/) and rendered inside a **Discord Components V2** card.

## How it works

1. Run `/games pachinko` (optionally setting `balls` from `1` to `5`, default `3`).
2. Vivy renders a live 640×480 3D preview of the tilted pachinko cabinet showing:
   - Staggered brass pegs and 3 bouncy arcade bumper posts
   - 2 motorized spinning pinwheels in the middle of the board
   - 7 glowing multiplier pockets at the bottom: `0x`, `1x`, `2x`, `10x JACKPOT`, `2x`, `1x`, `0x`
   - A color-coded 3D launch arrow at your selected lane and power level
3. Use the interactive Components V2 buttons to aim in-place:
   - **Row 1 (Lanes):** `1️⃣ Far Left`, `2️⃣ Left`, `3️⃣ Center`, `4️⃣ Right`, `5️⃣ Far Right`
   - **Row 2 (Power & Launch):** `🟢 Soft`, `🟡 Med`, `🔴 Max`, `🚀 DROP!`, `✖️ Quit`
4. Pressing `🚀 DROP!` simulates full 3D rigid-body physics (`implicitfast`, bouncy contacts, motorized hinge pinwheels, invisible front glass barrier) and updates the card with an H.264 MP4 replay, live score HUD, pocket breakdown, jackpot celebration, and a `🎰 Drop Again` button.

## Architecture

- [`scripts/mujoco_pachinko.py`](../../scripts/mujoco_pachinko.py) — Builds the procedural `MjSpec` pachinko cabinet, renders preview PNGs (`mode: "preview"`) and 640×480@30fps H.264 MP4 drops (`mode: "drop"`) with PIL pocket labels and HUD. Uses `MUJOCO_GL=osmesa` automatically on Linux.
- [`src/features/games/pachinko/`](../../src/features/games/pachinko/) — Slash command (`Pachinko`), session state, button routing (`games:pachinko:<id>:<action>`), and Components V2 card builders (`ui.rs`, `play.rs`).

## Configuration

Uses the shared MuJoCo Python runner (`VIVY_MUJOCO_PYTHON` env var or `python3` by default), with optional `[features.games.pachinko]` overrides:

```toml
[features.games.pachinko]
# python = "/path/to/venv/bin/python"
timeout_secs = 60
```
