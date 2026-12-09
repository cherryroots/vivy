# 3D MuJoCo Pachinko (`/games pachinko`)

An interactive 3D Japanese pachinko parlor machine powered by [MuJoCo](https://mujoco.org/), complete with a 30-ball steel cascade and real contact-driven synthesized arcade sound effects, rendered inside a **Discord Components V2** card.

## How it works

1. Run `/games pachinko` (optionally setting `balls` from `1` to `50`, default `30`).
2. Vivy renders a live 480×720 portrait 3D preview of the tilted pachinko parlor cabinet showing:
   - 12 staggered rows of dense gleaming brass nail pegs (~100 pins) plus angled side kickers and top corner guide rails
   - 4 glowing neon arcade bumper posts and 3 motorized spinning pinwheels
   - 7 luminous multiplier pockets at the bottom: `0x`, `1x`, `2x`, `10x JACKPOT`, `2x`, `1x`, `0x`
   - A color-coded 3D launch arrow at your selected lane and power level
3. Use the interactive Components V2 buttons to aim in-place:
   - **Row 1 (Lanes):** `1️⃣ Far Left`, `2️⃣ Left`, `3️⃣ Center`, `4️⃣ Right`, `5️⃣ Far Right`
   - **Row 2 (Power & Launch):** `🟢 Soft`, `🟡 Med`, `🔴 Max`, `🚀 DROP!`, `✖️ Quit`
4. Pressing `🚀 DROP!` streams gleaming chrome & gold steel pachinko balls down the board with full 3D rigid-body physics (`implicitfast`, elastic contacts, motorized hinge pinwheels, invisible front glass barrier), synthesizes a 44.1 kHz stereo arcade sound track directly from real MuJoCo contacts (brass peg *clinks*, neon bumper *dings*, pocket *ka-chings*, and `10x JACKPOT` ascending fanfares), and updates the card with an H.264 + AAC MP4 replay, live HUD, compact pocket summary, jackpot celebration, and a `🎰 Drop Again` button.

## Architecture

- [`scripts/mujoco_pachinko.py`](../../scripts/mujoco_pachinko.py) — Builds the procedural `MjSpec` portrait pachinko parlor cabinet, renders preview PNGs (`mode: "preview"`) and 480×720@30fps H.264/AAC MP4 cascades (`mode: "drop"`) with PIL pocket labels, live HUD, jackpot flash banners, and pure-NumPy stereo arcade audio synthesis. Uses `MUJOCO_GL=osmesa` automatically on Linux.
- [`src/features/games/pachinko/`](../../src/features/games/pachinko/) — Slash command (`Pachinko`), session state, button routing (`games:pachinko:<id>:<action>`), and Components V2 card builders (`ui.rs`, `play.rs`).

## Configuration

Uses the shared MuJoCo Python runner (`VIVY_MUJOCO_PYTHON` env var or `python3` by default), with optional `[features.games.pachinko]` overrides:

```toml
[features.games.pachinko]
# python = "/path/to/venv/bin/python"
timeout_secs = 60
```
