//! 3D MuJoCo Pachinko: an interactive Japanese arcade pachinko board rendered with MuJoCo
//! and presented via Discord Components V2.
//!
//! `/games pachinko` opens a live 3D board preview where the player picks one of 5 launch
//! lanes and a launch power (`Soft`, `Med`, `Max`), then hits `DROP!` to simulate full 3D
//! rigid-body physics through brass pegs, bumpers, and spinning pinwheels into 7 glowing
//! multiplier pockets (`0x`, `1x`, `2x`, `10x JACKPOT`, `2x`, `1x`, `0x`).
//!
//! - `ui.rs`: pure state, button IDs, score formatting, and Components V2 card builders
//!   (unit-tested without Discord or MuJoCo).
//! - `play.rs`: `/games pachinko`, session management, button handling, and invoking
//!   `scripts/mujoco_pachinko.py` via `crate::util::mujoco::run_script`.

mod play;
pub mod ui;

use serde::Deserialize;

pub use play::{Pachinko, on_component, pachinko};

/// `[features.games.pachinko]` settings.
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
