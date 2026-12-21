//! Memory: a folder of notes the chat model keeps between conversations, like
//! `/memories/users/123/games.md`. One folder per server, and a private one per person in DMs.
//!
//! The model reads and writes it with the `memory` tool, whose commands match Anthropic's
//! memory tool, so the same folder works with Claude's built-in memory later. Nothing is
//! pasted into the system prompt: each question only carries the list of file names.
//!
//! - `folder.rs`: the commands on a folder (pure, no Discord or database)
//! - `store.rs`: the tables and queries, and the log of every change
//! - `tool.rs`: the chat tool and the file list
//! - `commands.rs`: `/dashboard` Memory browser, edit/delete/forget modals & buttons
//! - `reflect.rs`: the daily reflection, where Vivy tidies her memory and updates her own notes
//!   and mood (which sets her Discord status)
//! - `mood.rs`: mood checks a few times a day, which follow the time of day
//! - `set_mood.rs`: the `set_mood` tool, for when a conversation changes her mood
//! - `face.rs`: her face, a picture per mood that becomes her avatar in each server
//! - `banner.rs`: her banner, a picture per time of day
//! - `name.rs`: her nickname, her name plus an emoji for her mood
//! - `diary.rs`: the weekly diary she posts in `diary_channels`
//! - `sweep.rs`: the slice of older notes each reflection rereads, with where they came from
//! - `check.rs`: `check_messages`, the reflection's read-only search of what people wrote
//! - `retry.rs`: waiting a few hours before a failed reflection or diary tries again
//! - `movies.rs`: logs resolved movie wheel rounds into `/memories/server/movies-watched.md`
//! - `recall.rs`: `recall_memory`, hybrid semantic (Gemini embeddings) and FTS5 recall

mod banner;
mod check;
pub mod commands;
mod diary;
mod face;
pub mod folder;
pub mod games;
mod mood;
pub mod movies;
mod name;
mod recall;
mod reflect;
mod retry;
mod set_mood;
pub mod store;
mod sweep;
mod tool;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;

use crate::ai::{ToolConcurrency, ToolDef};
use crate::core::feature::EventInterests;
use crate::core::{
    Asker, BotCtx, BotEvent, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, ModalInteraction, Panel, Result, Stat,
};
use crate::util::discord::Draft;

pub struct Memory;

fn memory_tab() -> DashboardTab {
    DashboardTab {
        key: "memory",
        emoji: "🧠",
        label: "Memory",
        order: 40,
        group: DashboardGroup::Personal,
    }
}

#[async_trait]
impl Feature for Memory {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn interests(&self) -> EventInterests {
        EventInterests::BOT_EVENTS
    }

    fn dashboard_tabs(&self, _ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        vec![memory_tab()]
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        let detail =
            commands::dashboard_summary(ctx, req.guild.map(|g| g.get()), req.user.get()).await?;
        Ok(vec![DashboardSummary {
            tab: memory_tab(),
            detail,
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "memory" {
            return Ok(None);
        }
        let draft = commands::render_dashboard(
            ctx,
            req.guild.map(|g| g.get()),
            req.user.get(),
            ctx.can_admin(req.user),
            ctx.is_owner(req.user),
        )
        .await?;
        Ok(Some(draft))
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![tool::def(), recall::def(), set_mood::def()]
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        commands::on_component(ctx, i, action).await
    }

    async fn on_modal(&self, ctx: &BotCtx, i: &ModalInteraction, action: &str) -> Result<()> {
        commands::on_modal(ctx, i, action).await
    }

    async fn on_bot_event(&self, ctx: &BotCtx, event: &BotEvent) -> Result<()> {
        match event {
            BotEvent::WheelRoundResolved {
                guild_id,
                season,
                round,
                winner,
                winner_name,
                movie,
            } => {
                movies::record(
                    ctx,
                    *guild_id,
                    *season,
                    *round,
                    *winner,
                    winner_name,
                    movie.as_deref(),
                )
                .await?;
            }
            BotEvent::WheelRoundUndone {
                guild_id,
                season,
                round,
            } => {
                movies::retract(ctx, *guild_id, *season, *round).await?;
            }
            BotEvent::GameFinished {
                guild_id,
                game,
                summary,
            } => {
                games::record(ctx, *guild_id, game, summary).await?;
            }
            BotEvent::ReminderFired { .. } => {}
        }
        Ok(())
    }

    fn tool_status(&self, tool: &str, args: &Value) -> Option<&'static str> {
        let cmd = args.get("command").and_then(Value::as_str);
        match tool {
            set_mood::NAME => Some("💭 Updating my mood…"),
            recall::NAME => Some("🔎 Searching my memories…"),
            _ => match cmd {
                Some("view") => Some("📖 Checking my notes…"),
                Some("delete") => Some("🗑️ Deleting memory…"),
                Some("rename") => Some("📝 Renaming memory…"),
                _ => Some("📝 Remembering…"),
            },
        }
    }

    fn dynamic_tool_status(&self, tool: &str, args: &Value) -> Option<String> {
        match tool {
            recall::NAME => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                Some(match query {
                    Some(q) => format!(
                        "🔎 Searching memories for “{}”…",
                        crate::util::shorten(q, 50)
                    ),
                    None => "🔎 Searching my memories…".to_string(),
                })
            }
            _ => self.tool_status(tool, args).map(str::to_string),
        }
    }

    fn tool_concurrency(&self, tool: &str, args: &Value) -> ToolConcurrency {
        match tool {
            recall::NAME => ToolConcurrency::ReadOnly,
            "memory" if args.get("command").and_then(Value::as_str) == Some("view") => {
                ToolConcurrency::ReadOnly
            }
            _ => ToolConcurrency::Mutating,
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<String> {
        match name {
            set_mood::NAME => set_mood::run(ctx, asker, args).await,
            recall::NAME => recall::run(ctx, asker, args).await,
            _ => tool::run(ctx, asker, args).await,
        }
    }

    /// The file list and (in servers) her mood every time, and Vivy's own notes about herself
    /// (with her faces) at the start of a conversation (a continued one still has them from
    /// its first answer). The mood comes every time so a change reaches a conversation
    /// already going.
    async fn chat_context(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        fresh: bool,
    ) -> Result<Option<String>> {
        let mut text = tool::chat_context(ctx, asker, fresh).await?;
        if fresh
            && asker.guild.is_some()
            && let Some(faces) = set_mood::faces_note(ctx).await
        {
            text = format!("{faces}\n{text}");
        }
        Ok(Some(text))
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        // `[features.memory]` is split over the settings of these parts, so a key is a
        // typo only when none of them reads it.
        let config = &ctx.config;
        config.warn_unknown(
            self.name(),
            &[
                config.ignored_by::<banner::Settings>(self.name()),
                config.ignored_by::<diary::Settings>(self.name()),
                config.ignored_by::<face::Settings>(self.name()),
                config.ignored_by::<mood::Settings>(self.name()),
                config.ignored_by::<name::Settings>(self.name()),
                config.ignored_by::<recall::Settings>(self.name()),
                config.ignored_by::<sweep::Settings>(self.name()),
            ],
        );
        // A folder that isn't there (a typo, or a path relative to the wrong place) would
        // otherwise only show as a Vivy with no face.
        for (key, what, dir) in [
            ("faces_dir", "faces", face::dir(ctx)),
            ("banners_dir", "banners", banner::dir(ctx)),
        ] {
            if let Some(dir) = dir
                && std::fs::read_dir(&dir).is_err()
            {
                tracing::warn!(
                    target: "config",
                    "config.toml: features.memory.{key} = {dir:?} can't be read (paths are \
                relative to the folder the bot runs in), so she has no {what}"
                );
            }
        }
        reflect::spawn(ctx);
        Ok(())
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let day_ago = Utc::now().timestamp() - 86_400;
        let ((files, folders), (changes, reflected)) = ctx
            .db
            .read(move |conn| Ok((store::stats(conn)?, store::activity(conn, day_ago)?)))
            .await?;
        let mut stats = vec![
            Stat::new("Files", files),
            Stat::new("Folders", folders),
            Stat::new("Changes today", changes),
        ];
        if let Some(at) = reflected {
            stats.push(Stat::new("Last reflection", format!("<t:{at}:R>")));
        }
        Ok(stats)
    }

    /// Her mood, what's on her mind and what she wonders about, from the mood file she
    /// rewrote last in an allowed server (the same one her Discord status comes from), with
    /// its face.
    async fn panels(&self, ctx: &BotCtx) -> Result<Vec<Panel>> {
        let Some((_, mood)) = reflect::newest_allowed_mood(ctx).await? else {
            return Ok(Vec::new());
        };
        let rows: Vec<Stat> = [
            ("Mood", "mood"),
            ("Thinking about", "thinking"),
            ("Wants to know", "wondering"),
        ]
        .into_iter()
        .filter_map(|(name, label)| Some(Stat::new(name, reflect::mood_line(&mood, label)?)))
        .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut panel = Panel::about_bot(ctx, rows);
        panel.picture = face::panel_picture(ctx, &mood).await;
        Ok(vec![panel])
    }
}

/// Checks every split settings struct under `[features.memory]` and records unknown keys.
pub(super) fn check_settings(config: &crate::core::config::Config) -> anyhow::Result<()> {
    config.feature_part::<banner::Settings>("memory")?;
    config.feature_part::<diary::Settings>("memory")?;
    config.feature_part::<face::Settings>("memory")?;
    config.feature_part::<mood::Settings>("memory")?;
    config.feature_part::<name::Settings>("memory")?;
    config.feature_part::<recall::Settings>("memory")?;
    config.feature_part::<sweep::Settings>("memory")?;
    config.warn_unknown(
        "memory",
        &[
            config.ignored_by::<banner::Settings>("memory"),
            config.ignored_by::<diary::Settings>("memory"),
            config.ignored_by::<face::Settings>("memory"),
            config.ignored_by::<mood::Settings>("memory"),
            config.ignored_by::<name::Settings>("memory"),
            config.ignored_by::<recall::Settings>("memory"),
            config.ignored_by::<sweep::Settings>("memory"),
        ],
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_bot_event_interest_and_memory_tab() {
        assert_eq!(Memory.interests(), EventInterests::BOT_EVENTS);
        let tab = memory_tab();
        assert_eq!(tab.key, "memory");
        assert_eq!(tab.label, "Memory");
        assert_eq!(tab.group, DashboardGroup::Personal);
    }

    #[test]
    fn tool_concurrency_treats_recall_and_memory_view_only_as_read_only() {
        assert_eq!(
            Memory.tool_concurrency("recall_memory", &serde_json::json!({"query": "x"})),
            ToolConcurrency::ReadOnly
        );
        assert_eq!(
            Memory.tool_concurrency("memory", &serde_json::json!({"command": "view"})),
            ToolConcurrency::ReadOnly
        );
        for cmd in ["create", "str_replace", "insert", "delete", "rename"] {
            assert_eq!(
                Memory.tool_concurrency("memory", &serde_json::json!({"command": cmd})),
                ToolConcurrency::Mutating
            );
        }
        assert_eq!(
            Memory.tool_concurrency("memory", &serde_json::json!({})),
            ToolConcurrency::Mutating
        );
        assert_eq!(
            Memory.tool_concurrency("set_mood", &serde_json::json!({})),
            ToolConcurrency::Mutating
        );
    }
}
