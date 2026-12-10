//! Connect 4 (`/games connect4`): classic 7×6 4-in-a-row playable 1v1 or solo against
//! Vivy's built-in alpha-beta AI, rendered as crisp SVG→PNG boards inside Discord
//! Components V2 cards.
//!
//! - `game.rs`: pure 7×6 board rules, win detection, and negamax/alpha-beta AI
//! - `render.rs`: pure SVG→PNG board renderer via `crate::util::svg::to_png`
//! - `ui.rs`: Components V2 card builders and custom ID helpers
//! - `play.rs`: `/games connect4` slash command and button interaction handler
//! - `stats.rs`: SQLite match recording and `/games leaderboard` / `resetleaderboard`

mod game;
mod play;
mod render;
pub mod stats;
pub mod ui;

pub use play::{Connect4, connect4, on_component};
pub use stats::{MIGRATION, leaderboard, reset_leaderboard};
