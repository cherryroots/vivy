//! Logs concise finished-game highlights into `/memories/server/game-highlights.md`.
//!
//! Games publish [`crate::core::BotEvent::GameFinished`] when a match ends; memory listens
//! here so Vivy remembers memorable server wins without the two features importing each other.

use chrono::Utc;
use rusqlite::Connection;
use tracing::{info, warn};

use super::folder::{self, MAX_FILE};
use super::{recall, store};
use crate::core::{BotCtx, Result};
use crate::util::discord::GuildId;
use crate::util::shorten;

/// The server memory file where finished game highlights are logged.
pub const PATH: &str = "/memories/server/game-highlights.md";
const HEADER: &str = "# Server game highlights";

/// Records a finished game highlight in the server's memory folder when `memory` is allowed.
pub async fn record(ctx: &BotCtx, guild_id: GuildId, game: &str, summary: &str) -> Result<()> {
    if !ctx.gate("memory").allows_guild(guild_id) {
        return Ok(());
    }
    let scope = store::scope(Some(guild_id.get()), ctx.bot_id.get());
    let recall_scope = scope.clone();
    let bot_id = ctx.bot_id.get();
    let now = Utc::now();
    let date = now.format("%Y-%m-%d").to_string();
    let timestamp = now.timestamp();
    let game = game.to_string();
    let summary = summary.to_string();

    let saved = ctx
        .db
        .call(move |conn| record_in_db(conn, &scope, bot_id, timestamp, &date, &game, &summary))
        .await?;

    if saved {
        recall::refresh_paths_bg(ctx, recall_scope, vec![PATH.to_string()]);
        info!(guild = guild_id.get(), "logged game highlight to {PATH}");
    }
    Ok(())
}

fn record_in_db(
    conn: &mut Connection,
    scope: &str,
    bot_id: u64,
    now: i64,
    date: &str,
    game: &str,
    summary: &str,
) -> Result<bool> {
    let tx = conn.transaction()?;
    let before = store::load(&tx, scope)?;
    let mut after = before.clone();
    let updated = append_highlight(before.get(PATH).map(String::as_str), date, game, summary);
    after.insert(PATH.to_string(), updated);
    if let Err(err) = folder::check_limits(&before, &after) {
        warn!("skipping {PATH} update in {scope}: {err}");
        return Ok(false);
    }
    store::save(&tx, scope, &before, &after, bot_id, now)?;
    tx.commit()?;
    Ok(true)
}

fn render(lines: &[String]) -> String {
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Appends one sanitized highlight bullet and trims oldest `- ...` entries from the top to
/// stay strictly within [`MAX_FILE`] (8 KB).
pub(crate) fn append_highlight(
    existing: Option<&str>,
    date: &str,
    game: &str,
    summary: &str,
) -> String {
    let mut lines: Vec<String> = match existing {
        Some(text) if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
        _ => vec![HEADER.to_string()],
    };
    let clean_summary = shorten(
        &summary.split_whitespace().collect::<Vec<_>>().join(" "),
        220,
    );
    let clean_game = game.split_whitespace().collect::<Vec<_>>().join(" ");
    lines.push(format!("- {date} ({clean_game}): {clean_summary}"));
    let mut written_idx = lines.len() - 1;

    while render(&lines).len() > MAX_FILE {
        let Some(oldest) = lines
            .iter()
            .enumerate()
            .position(|(idx, line)| idx != written_idx && line.starts_with("- "))
        else {
            break;
        };
        lines.remove(oldest);
        if oldest < written_idx {
            written_idx -= 1;
        }
    }
    render(&lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::memory::folder::Folder;

    #[test]
    fn appends_highlights_and_trims_under_max_file() {
        let mut content = String::new();
        for i in 1..=140 {
            let summary = format!("Alice defeated Bob in match #{i:03} with a dramatic comeback");
            content = append_highlight(
                (!content.is_empty()).then_some(content.as_str()),
                "2026-12-16",
                "Connect 4",
                &summary,
            );
            assert!(
                content.len() <= MAX_FILE,
                "len {} > {MAX_FILE}",
                content.len()
            );
        }
        assert!(content.starts_with("# Server game highlights\n"));
        assert!(!content.contains("match #001"));
        assert!(content.contains("match #140"));

        let before = Folder::new();
        let mut after = Folder::new();
        after.insert(PATH.to_string(), content);
        assert!(folder::check_limits(&before, &after).is_ok());
    }
}
