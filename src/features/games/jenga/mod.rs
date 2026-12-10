//! 3D Physics Jenga: a 12-layer MuJoCo wooden tower playable solo or 1v1 via Discord
//! Components V2.
//!
//! - `ui.rs`: pure tower rules, turn state, custom IDs, and Components V2 card builders
//!   (unit-tested, no Discord or subprocess I/O).
//! - `play.rs`: `/games jenga`, button/menu handling, and running `scripts/mujoco_jenga.py`
//!   via `crate::util::mujoco::run_script`.
//! - `stats.rs`: SQLite tower recording and `/games leaderboard` / `resetleaderboard`.

mod play;
pub mod stats;
pub mod ui;

use serde::Deserialize;

pub use play::{Jenga, jenga, on_component};
pub use stats::{MIGRATION, leaderboard, reset_leaderboard};

/// `[features.games.jenga]` settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Optional Python binary override (otherwise `VIVY_MUJOCO_PYTHON` or `python3`).
    pub python: Option<String>,
    /// Maximum seconds to allow the MuJoCo simulation script to run.
    pub timeout_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            python: None,
            timeout_secs: 60,
        }
    }
}
