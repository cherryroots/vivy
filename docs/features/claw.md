# 3D Arcade Claw Machine (`/games claw`)

An interactive 3D physics arcade claw machine built with **MuJoCo** and **Discord Components V2**.

## How it works

1. Run `/games claw` in a server channel to spawn a seeded 3D claw machine stocked with 11 physics-settled plushies and gachapon capsules (including a plushie textured with the player's avatar when available).
2. A **Discord Components V2** card displays a live 640×480 preview (`claw_preview.png`) with a laser crosshair projected onto the prize pile and interactive D-pad controls:
   - Row 1: `⬅️` | `⬆️` | `⬇️` | `➡️` | `🎯 DROP CLAW!`
   - Row 2: `🔄 New Machine` | `✖️ Quit`
3. Each directional press nudges the gantry on a clamped 9×9 grid (`-4..=4`) and re-renders `claw_preview.png` in-place from the exact same settled prize poses (<0.4s).
4. Pressing `🎯 DROP CLAW!` disables the controls, runs a full 6.5-second MuJoCo simulation (`scripts/mujoco_claw.py`, `"mode": "drop"`) with an articulated 3-prong gantry claw (hinge joints, `implicitfast`, elliptic friction cones), and updates the V2 card in-place with the H.264 MP4 replay (`claw_play.mp4`), win / near-miss commentary, and a `🕹️ Play Again` button.

## Files

- `scripts/mujoco_claw.py`: Headless MuJoCo 3D cabinet, prize pile, laser sight, articulated 3-prong claw, and `ffmpeg` H.264 MP4 + arcade HUD renderer (`preview` and `drop` modes via JSON on stdin/stdout). Uses `MUJOCO_GL=osmesa` on Linux and native OpenGL on macOS.
- `src/features/games/claw/mod.rs`: Module exports and `[features.games.claw]` settings (`session_seconds`, `python`, `timeout_secs`).
- `src/features/games/claw/ui.rs`: Grid clamping, session state transitions, button custom IDs (`games:claw:<id>:<action>`), and Components V2 `Draft` builders.
- `src/features/games/claw/play.rs`: `/games claw` command, component interaction handler, idle timeout task, and `crate::util::mujoco::run_script` bridge.
