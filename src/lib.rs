//! Vivy library root: exposes the bot's modules inside the single `vivy` crate so
//! integration, concurrency, and property test binaries under `tests/` can exercise the
//! real dispatcher, AI providers, SQLite stores, and feature modules directly.

pub mod ai;
pub mod core;
pub mod features;
pub mod util;

pub use crate::core::config::Config;

use std::sync::Arc;

/// Runs every owner's database migrations: core, Claude's tables, and every feature.
pub fn migrate_all(
    conn: &mut rusqlite::Connection,
    features: &[Arc<dyn crate::core::Feature>],
) -> anyhow::Result<usize> {
    let mut ran = 0;
    ran += core::db::migrate(conn, "core", core::db::CORE_MIGRATIONS)?;
    // Claude's saved uploads (see ai/claude/uploads.rs).
    ran += core::db::migrate(conn, "claude", ai::claude::UPLOAD_MIGRATIONS)?;
    ran += core::db::migrate(conn, "claude_keep_warm", ai::claude::KEEP_WARM_MIGRATIONS)?;
    for feature in features {
        ran += core::db::migrate(conn, feature.name(), feature.migrations())?;
    }
    if features.iter().any(|f| f.name() == "snails") {
        features::snails::store::migrate_picture_crops(conn)?;
    }
    Ok(ran)
}
