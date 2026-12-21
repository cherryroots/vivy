//! The `Feature` trait: the one thing every feature implements.
//!
//! A feature declares what it adds (commands, mention prefixes, tables, an import from
//! voltgpt) and handles the events it cares about. Every method has a default that does
//! nothing, so a feature only writes the ones it uses. The dispatcher calls these methods;
//! a feature never registers anything by hand.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use twilight_model::gateway::GatewayReaction;

use super::interaction::{Command, ComponentInteraction, ModalInteraction};
use super::{BotCtx, BotEvent, Result};
pub use crate::ai::ToolConcurrency;
use crate::ai::{ToolDef, ToolReply};
use crate::util::discord::{ChannelId, Draft, GuildId, Message, MessageId, UserId};

/// High-frequency gateway or internal broadcast event categories a [`Feature`] subscribes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventInterests(u8);

impl EventInterests {
    pub const NONE: Self = Self(0);
    pub const MESSAGES: Self = Self(1 << 0);
    pub const MESSAGE_EDITS: Self = Self(1 << 1);
    pub const MESSAGE_DELETES: Self = Self(1 << 2);
    pub const REACTIONS: Self = Self(1 << 3);
    pub const BOT_EVENTS: Self = Self(1 << 4);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl std::ops::BitOr for EventInterests {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

#[async_trait]
pub trait Feature: Send + Sync + 'static {
    /// The feature's name. Also its `[features.<name>]` config section, the first part of
    /// its button IDs (`<name>:<action>:...`), and its label in logs.
    fn name(&self) -> &'static str;

    // ---- Declarations, read once at startup ----

    /// Declares which high-frequency gateway / internal broadcast events this feature listens to.
    /// Defaults to [`EventInterests::NONE`].
    fn interests(&self) -> EventInterests {
        EventInterests::NONE
    }

    /// Slash commands.
    fn commands(&self) -> Vec<Command> {
        Vec::new()
    }

    /// SQL migrations for the feature's tables. See [`crate::core::db::migrate`].
    fn migrations(&self) -> &'static [&'static str] {
        &[]
    }

    /// Words that send a bot mention to this feature: "@Vivy remind me ..." goes to the
    /// feature that lists "remind me". Matching ignores case; the longest prefix wins.
    fn mention_prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    /// Functions this feature offers to the chat model, like `create_reminder`. Chat lists
    /// the tools of every feature that is enabled where the conversation happens.
    fn tools(&self) -> Vec<ToolDef> {
        Vec::new()
    }

    /// Provider-aware variant of [`Feature::tools`]: features whose tool schemas depend on
    /// provider capabilities (e.g. `get_message`'s `open_files` when `opens_files` is true)
    /// override this method so both `chat` and `routines` stay in sync without cross-feature
    /// imports.
    fn tools_for_provider(&self, _opens_files: bool) -> Vec<ToolDef> {
        self.tools()
    }

    /// The line chat shows under its answer while one of [`Feature::tools`] runs, like
    /// "🎨 Drawing, this can take a minute…". `args` are the call's arguments, for tools
    /// that do different things ("📖 Checking my notes…" vs "📝 Remembering…"). `None`
    /// shows a plain "🔧 Tool name…".
    fn tool_status(&self, _tool: &str, _args: &serde_json::Value) -> Option<&'static str> {
        None
    }

    /// Argument-aware status line shown while one of [`Feature::tools`] runs, like
    /// `"🔍 Searching messages for “cats”…"`. Defaults to [`Feature::tool_status`].
    fn dynamic_tool_status(&self, tool: &str, args: &serde_json::Value) -> Option<String> {
        self.tool_status(tool, args).map(str::to_string)
    }

    /// Whether calling `tool` with `args` is read-only (safe to execute in parallel with
    /// adjacent read-only tool calls) or mutating (runs sequentially as an ordering barrier).
    fn tool_concurrency(&self, _tool: &str, _args: &serde_json::Value) -> ToolConcurrency {
        ToolConcurrency::Mutating
    }

    /// Runs one of [`Feature::tools`] for the person who asked. Returns text for the model.
    /// An error is shown to the model as the result, so it can fix its call and try again;
    /// use [`crate::core::user_error`] for messages meant for it.
    async fn run_tool(
        &self,
        _ctx: &BotCtx,
        _asker: &Asker,
        name: &str,
        _args: &serde_json::Value,
    ) -> Result<String> {
        anyhow::bail!("{} has no tool named {name}", self.name())
    }

    /// Like [`Feature::run_tool`], for a tool that also shows the model pictures, like a
    /// profile picture, or makes files for the answer, like a drawing. Chat calls this
    /// one; by default it runs `run_tool`, with no pictures or files.
    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<ToolReply> {
        Ok(self.run_tool(ctx, asker, name, args).await?.into())
    }

    /// Text chat adds to the asker's question, for this answer only: what the model should
    /// know right now without calling a tool, like the names of the memory files. It is saved
    /// with the question and sent in a `<context>` block just before it, so the system
    /// prompt and earlier turns stay the same and cached, and the question comes last.
    /// `fresh` is true when the model reads the conversation from the start; otherwise it
    /// continues an earlier answer and still has the context it got then.
    async fn chat_context(
        &self,
        _ctx: &BotCtx,
        _asker: &Asker,
        _fresh: bool,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Numbers for the control panel's status message.
    async fn stats(&self, _ctx: &BotCtx) -> Result<Vec<Stat>> {
        Ok(Vec::new())
    }

    /// Full-width boxes on the status message, for text that is too long for a stat line.
    /// Panels with the same title, from any feature, are shown as one box.
    async fn panels(&self, _ctx: &BotCtx) -> Result<Vec<Panel>> {
        Ok(Vec::new())
    }

    /// Lightweight `/dashboard` tab descriptors for autocomplete (role & scope checks only;
    /// NO SQLite queries, disk sweeps, or `vivy-sandboxd` RPCs).
    fn dashboard_tabs(&self, _ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        Vec::new()
    }

    /// Tabs this feature contributes to the unified `/dashboard` Components V2 hub, with
    /// live one-line overview summaries.
    async fn dashboard_summaries(
        &self,
        _ctx: &BotCtx,
        _req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        Ok(Vec::new())
    }

    /// Renders a `/dashboard` tab owned by this feature as an ephemeral Components V2
    /// [`Draft`]. Returns `Ok(None)` when this feature does not own `tab`.
    async fn render_dashboard_tab(
        &self,
        _ctx: &BotCtx,
        _req: &DashboardCtx,
        _tab: &str,
    ) -> Result<Option<Draft>> {
        Ok(None)
    }

    // ---- Lifecycle ----

    /// Called once after connecting to Discord. Start background tasks here with
    /// `ctx.tasks.spawn(...)` and stop them when `ctx.shutdown` is cancelled. A task that
    /// runs on a loop shows its timer on the status picture through `ctx.timers` (see
    /// [`crate::core::timers`]).
    async fn start(&self, _ctx: &BotCtx) -> Result<()> {
        Ok(())
    }

    // ---- Events ----

    /// A message that mentions the bot and starts with one of [`Feature::mention_prefixes`].
    /// `rest` is the text after the mention and the prefix. Returning [`Mention::PassOn`]
    /// hands the whole message to chat (the feature with the empty prefix) instead.
    async fn on_mention(&self, _ctx: &BotCtx, _msg: &Message, _rest: &str) -> Result<Mention> {
        Ok(Mention::PassOn)
    }

    /// Every message from a human, mention or not.
    async fn on_message(&self, _ctx: &BotCtx, _msg: &Message) -> Result<()> {
        Ok(())
    }

    async fn on_reaction_add(&self, _ctx: &BotCtx, _reaction: &GatewayReaction) -> Result<()> {
        Ok(())
    }

    /// A message was edited, or Discord added a link preview to it later. Discord sends the
    /// whole message as it is now.
    async fn on_message_edit(&self, _ctx: &BotCtx, _msg: &Message) -> Result<()> {
        Ok(())
    }

    /// Messages were deleted (one, or several at once by a moderator).
    async fn on_messages_deleted(
        &self,
        _ctx: &BotCtx,
        _channel: ChannelId,
        _messages: &[MessageId],
    ) -> Result<()> {
        Ok(())
    }

    /// A button or select menu whose ID starts with this feature's name.
    /// `action` is the rest of the ID: for `reminders:snooze:12:10` it is `snooze:12:10`.
    async fn on_component(
        &self,
        _ctx: &BotCtx,
        _interaction: &ComponentInteraction,
        _action: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// A submitted modal whose ID starts with this feature's name.
    async fn on_modal(
        &self,
        _ctx: &BotCtx,
        _interaction: &ModalInteraction,
        _action: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// An event published by another feature (see `core/events.rs`).
    async fn on_bot_event(&self, _ctx: &BotCtx, _event: &BotEvent) -> Result<()> {
        Ok(())
    }
}

/// Visual grouping for `/dashboard` tabs so personal tools stay separate from admin/owner panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum DashboardGroup {
    #[default]
    Personal,
    Admin,
    Owner,
}

/// Identifies a tab contributed by a feature to the unified `/dashboard` V2 hub.
#[derive(Debug, Clone)]
pub struct DashboardTab {
    pub key: &'static str,
    pub emoji: &'static str,
    pub label: &'static str,
    pub order: u8,
    pub group: DashboardGroup,
}

/// One live summary row shown on the `/dashboard` overview card.
#[derive(Debug, Clone)]
pub struct DashboardSummary {
    pub tab: DashboardTab,
    pub detail: String,
}

/// Context for rendering `/dashboard` summaries or a specific tab.
#[derive(Debug, Clone)]
pub struct DashboardCtx {
    pub user: UserId,
    pub guild: Option<GuildId>,
    pub channel: ChannelId,
    pub thread_parent: Option<ChannelId>,
}

/// What [`Feature::on_mention`] did with a mention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mention {
    /// Answered it.
    Handled,
    /// Couldn't make sense of it, like "remind me what the movie was called": the dispatcher
    /// gives the whole message to chat, which can answer or ask what was meant.
    PassOn,
}

/// The person a chat tool runs for, and where they asked. Tools act as this person: they only
/// see what this person can see and only change this person's things.
#[derive(Debug, Clone)]
pub struct Asker {
    pub user: UserId,
    pub guild: Option<GuildId>,
    pub channel: ChannelId,
    /// The message that asked.
    pub message: MessageId,
    /// Messages tools sent as part of the answer, like a voice message.
    pub posted: Posted,
}

/// Messages a tool sent as part of the answer, so chat treats them like its own: a reply to
/// one continues the conversation, ❌ deletes them too, and their text (like what a voice
/// message says) is kept in the conversation's history. Shared by the clones of an [`Asker`].
#[derive(Debug, Clone, Default)]
pub struct Posted(Arc<Mutex<Vec<(MessageId, String)>>>);

impl Posted {
    pub fn add(&self, message: MessageId, text: impl Into<String>) {
        self.0.lock().unwrap().push((message, text.into()));
    }

    pub fn ids(&self) -> Vec<MessageId> {
        self.0.lock().unwrap().iter().map(|(id, _)| *id).collect()
    }

    pub fn texts(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }
}

/// One line on the control panel, like "Pending: 4".
#[derive(Debug, Clone)]
pub struct Stat {
    pub name: String,
    pub value: String,
}

impl Stat {
    pub fn new(name: impl Into<String>, value: impl ToString) -> Stat {
        Stat {
            name: name.into(),
            value: value.to_string(),
        }
    }
}

/// A box of longer text on the control panel, like Vivy's mood. Each row is a label and a
/// line or two of text.
#[derive(Debug, Clone)]
pub struct Panel {
    pub title: String,
    pub rows: Vec<Stat>,
    /// A small square picture drawn on the right of the box, as a PNG `data:` URL, like
    /// Vivy's face. Not shown in the embed fallback.
    pub picture: Option<String>,
}

impl Panel {
    /// The box about the bot herself ("Vivy's mind"), which several features add rows to.
    pub fn about_bot(ctx: &BotCtx, rows: Vec<Stat>) -> Panel {
        Panel {
            title: format!("{}'s mind", ctx.bot_name),
            rows,
            picture: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticStatusFeature;

    impl Feature for StaticStatusFeature {
        fn name(&self) -> &'static str {
            "static_status"
        }

        fn tool_status(&self, tool: &str, _args: &serde_json::Value) -> Option<&'static str> {
            (tool == "ping").then_some("🏓 Pinging…")
        }
    }

    #[test]
    fn dynamic_tool_status_defaults_to_tool_status() {
        let f = StaticStatusFeature;
        assert_eq!(
            f.dynamic_tool_status("ping", &serde_json::json!({})),
            Some("🏓 Pinging…".to_string())
        );
        assert_eq!(f.dynamic_tool_status("other", &serde_json::json!({})), None);
    }

    #[test]
    fn event_interests_bitflags_and_feature_defaults() {
        let f = StaticStatusFeature;
        assert_eq!(f.interests(), EventInterests::NONE);

        let combined = EventInterests::MESSAGES | EventInterests::REACTIONS;
        assert!(combined.contains(EventInterests::NONE));
        assert!(combined.contains(EventInterests::MESSAGES));
        assert!(combined.contains(EventInterests::REACTIONS));
        assert!(combined.contains(combined));
        assert!(!combined.contains(EventInterests::MESSAGE_EDITS));
        assert!(!combined.contains(EventInterests::MESSAGE_DELETES));
        assert!(!combined.contains(EventInterests::BOT_EVENTS));

        let snails = EventInterests::MESSAGES
            .union(EventInterests::MESSAGE_EDITS)
            .union(EventInterests::MESSAGE_DELETES);
        assert!(snails.contains(EventInterests::MESSAGES | EventInterests::MESSAGE_DELETES));
        assert!(!snails.contains(EventInterests::REACTIONS));
    }
}
