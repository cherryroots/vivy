# Ragdoll Sumo

A 3D physics sumo duel and battle royale rendered with MuJoCo. `/games sumo` drops 2 to 8 server members as wobbly articulated ragdolls onto a raised circular sumo *dohyo* suspended over a dark void, complete with their Discord avatars on their faces and chests, distinct accent colors, and arena hazards. When the match ends, Vivy posts the MP4 replay alongside the elimination order and winner.

## Playing it

- **Open lobby (`/games sumo`):** opens a lobby in the channel with the host already entered. Anyone in the server can press **Join** or **Leave** (2 to 8 fighters). The host (or a bot admin) presses **Start** once at least 2 fighters are in, or **Cancel** to close it. Unstarted lobbies time out after `lobby_seconds` (default 120s).
- **Instant 1v1 duel (`/games sumo opponent:@someone`):** skips the lobby and immediately simulates a head-to-head match against the chosen person.
- **Hazards (`hazard`):**
  - `sweeper`: a red-and-yellow striped rotating sweeper bar that speeds up over the match.
  - `boulders`: heavy spheres periodically dropping onto the ring.
  - `chaos` (default): both the rotating sweeper bar and falling boulders.

A channel runs one sumo match at a time. A fighter is eliminated by ring-out once their torso drops below `z < -0.6` off the edge of the dohyo. The simulation stops 1.2 seconds after one fighter remains (or at 10.0 seconds max, awarding the win to the survivor closest to the center).

## Settings

Under `[features.games.sumo]`:

- `lobby_seconds` (default `120`): how long an open lobby waits before timing out.
- `python` (optional): path to the Python binary with `mujoco`, `numpy`, and `pillow` installed (falls back to `VIVY_MUJOCO_PYTHON`, then `python3`).
- `timeout_secs` (default `60`): maximum seconds to allow the MuJoCo simulation and `ffmpeg` encode to run.

The `[features.games]` gate keys apply to Ragdoll Sumo like the other games under `/games`.

## Files

| File | What it holds |
|---|---|
| `scripts/mujoco_sumo.py` | Procedural MuJoCo `MjSpec` dohyo arena, articulated ragdolls with avatar textures, active sumo shoving + hazards, ring-out detection, PIL HUD overlay, and `ffmpeg` H.264 MP4 encoding. |
| `src/features/games/sumo/mod.rs` | `Settings` and public exports (`Sumo`, `sumo`, `on_component`). |
| `src/features/games/sumo/lobby.rs` | Pure lobby state machine, fighter color palette, button IDs (`games:sumo:<game>:<action>`), lobby embeds, and match result formatting + unit tests. |
| `src/features/games/sumo/play.rs` | `/games sumo` command, Join/Leave/Start/Cancel button handling, Discord avatar downloads via `util::people::profile_picture`, and running `scripts/mujoco_sumo.py` via `util::mujoco::run_script`. |
