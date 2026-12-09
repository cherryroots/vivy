//! Ragdoll Sumo: a 3D physics battle royale or 1v1 duel on a suspended sumo dohyo.
//! `/games sumo` either starts an instant 1v1 duel when `@opponent` is given, or opens a
//! lobby where 2 to 8 server members join and the host presses Start.
//!
//! - `lobby.rs`: lobby state transitions, fighter color palette, button IDs, embeds, and
//!   match result formatting (pure, unit-tested).
//! - `play.rs`: `/games sumo`, button handling, avatar downloads, MuJoCo simulation via
//!   `crate::util::mujoco::run_script`, and posting the MP4 replay.

pub mod lobby;
mod play;

use serde::Deserialize;

pub use play::{Sumo, on_component, sumo};

/// `[features.games.sumo]` settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// How long a lobby stays open before timing out, in seconds.
    pub lobby_seconds: u64,
    /// Optional Python binary override (otherwise `VIVY_MUJOCO_PYTHON` or `python3`).
    pub python: Option<String>,
    /// Maximum seconds to allow the MuJoCo simulation script to run.
    pub timeout_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            lobby_seconds: 120,
            python: None,
            timeout_secs: 60,
        }
    }
}
