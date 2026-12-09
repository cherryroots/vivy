//! 3D Arcade Claw Machine (`/games claw`): interactive MuJoCo claw machine with
//! Discord Components V2 live D-pad aiming and physics-simulated grab replays.
//!
//! - `ui.rs`: grid coordinates, machine state transitions, button custom IDs, and
//!   Discord Components V2 card builders (pure, unit-tested).
//! - `play.rs`: `/games claw` command handler, button interaction dispatch, optional
//!   server member avatar downloads, and `scripts/mujoco_claw.py` execution.

mod play;
pub mod ui;

use serde::Deserialize;

pub use play::{Claw, claw, on_component};

/// `[features.games.claw]` settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// How long an idle claw machine session stays active before closing, in seconds.
    pub session_seconds: u64,
    /// Optional Python binary override (otherwise `VIVY_MUJOCO_PYTHON` or `python3`).
    pub python: Option<String>,
    /// Maximum seconds to allow the MuJoCo script to run.
    pub timeout_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            session_seconds: 300,
            python: None,
            timeout_secs: 60,
        }
    }
}
