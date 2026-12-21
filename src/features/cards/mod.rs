//! Interactive Discord UI cards: live polls, event RSVPs, and claimable checklists
//! rendered with Discord Components V2 and persisted in SQLite.
//!
//! - `store.rs`: SQLite tables, migrations, and atomic vote/RSVP/claim/close queries
//! - `ui.rs`: pure Components V2 card builders and custom ID helpers
//! - `tools.rs`: chat tools (`create_interactive_card`, `close_interactive_card`)

pub mod store;
mod tools;
pub mod ui;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};

use anyhow::bail;
use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

use self::store::{CardKind, CloseOutcome, ReopenOutcome, RevealNav, ToggleOutcome};
use self::ui::Action;
use crate::ai::{ToolConcurrency, ToolDef};
use crate::core::{
    Asker, BotCtx, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, Respond as _, Response, Result, Stat,
};
use crate::util::discord::{ChannelId, Draft, MessageId, member_name, no_pings};

static CARD_LOCKS: LazyLock<std::sync::Mutex<HashMap<i64, Weak<AsyncMutex<()>>>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Returns a per-card async mutex used to serialize DB state transitions with their
/// corresponding Discord `UpdateMessage`/edit HTTP calls.
pub(super) fn card_lock(card_id: i64) -> Arc<AsyncMutex<()>> {
    let mut map = CARD_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&card_id).and_then(Weak::upgrade) {
        return existing;
    }
    if map.len() > 256 {
        map.retain(|_, v| v.strong_count() > 0);
    }
    let lock = Arc::new(AsyncMutex::new(()));
    map.insert(card_id, Arc::downgrade(&lock));
    lock
}

pub struct Cards;

fn cards_tab() -> DashboardTab {
    DashboardTab {
        key: "cards",
        emoji: "🃏",
        label: "Cards",
        order: 45,
        group: DashboardGroup::Personal,
    }
}

#[async_trait]
impl Feature for Cards {
    fn name(&self) -> &'static str {
        "cards"
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        tools::defs()
    }

    fn tool_status(&self, tool: &str, _args: &serde_json::Value) -> Option<&'static str> {
        match tool {
            tools::CREATE_TOOL => Some("🃏 Creating an interactive card…"),
            tools::CLOSE_TOOL => Some("🔒 Closing the interactive card…"),
            tools::REOPEN_TOOL => Some("🔓 Reopening the interactive card…"),
            tools::LIST_TOOL => Some("🃏 Checking interactive cards…"),
            _ => None,
        }
    }

    fn dynamic_tool_status(&self, tool: &str, args: &serde_json::Value) -> Option<String> {
        match tool {
            tools::CREATE_TOOL => {
                let kind = args
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                Some(match kind {
                    Some(k) => format!("🃏 Creating {k} card…"),
                    None => "🃏 Creating an interactive card…".to_string(),
                })
            }
            tools::CLOSE_TOOL => {
                let id = args
                    .get("card_id")
                    .and_then(serde_json::Value::as_i64)
                    .filter(|&n| n > 0);
                Some(match id {
                    Some(n) => format!("🔒 Closing card #{n}…"),
                    None => "🔒 Closing the interactive card…".to_string(),
                })
            }
            tools::REOPEN_TOOL => {
                let id = args
                    .get("card_id")
                    .and_then(serde_json::Value::as_i64)
                    .filter(|&n| n > 0);
                Some(match id {
                    Some(n) => format!("🔓 Reopening card #{n}…"),
                    None => "🔓 Reopening the interactive card…".to_string(),
                })
            }
            _ => self.tool_status(tool, args).map(str::to_string),
        }
    }

    fn dashboard_tabs(&self, _ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        vec![cards_tab()]
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        let guild_id = req.guild.map(|g| g.get());
        let channel_id = req.channel.get();
        let (open, total) = ctx
            .db
            .read(move |conn| Ok(store::scope_counts(conn, guild_id, channel_id)?))
            .await?;
        let detail = if total == 0 {
            "No cards yet".to_string()
        } else if open == total {
            format!("{open} open")
        } else {
            format!("{open} open · {total} total")
        };
        Ok(vec![DashboardSummary {
            tab: cards_tab(),
            detail,
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "cards" {
            return Ok(None);
        }
        let guild_id = req.guild.map(|g| g.get());
        let channel_id = req.channel.get();
        let cards = ctx
            .db
            .read(move |conn| Ok(store::list_cards(conn, guild_id, channel_id, true, 50)?))
            .await?;
        Ok(Some(ui::render_dashboard_list(
            &cards,
            0,
            None,
            req.user.get(),
            ctx.can_admin(req.user),
            None,
        )))
    }

    fn tool_concurrency(&self, tool: &str, _args: &serde_json::Value) -> ToolConcurrency {
        if tool == tools::LIST_TOOL {
            ToolConcurrency::ReadOnly
        } else {
            ToolConcurrency::Mutating
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<String> {
        tools::run(ctx, asker, name, args).await
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let stats = ctx.db.read(|conn| Ok(store::stats(conn)?)).await?;
        Ok(vec![
            Stat::new("Open cards", stats.open_cards),
            Stat::new("Total responses", stats.total_responses),
        ])
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        let Some(parsed) = ui::parse_action(action) else {
            bail!("unknown cards action {action:?}");
        };

        let guild_id = i.guild_id.map(|g| g.get());
        let channel_id = i.channel_id.get();
        let message_id = i.message.id.get();
        let user_id = i.user.id.get();
        let is_admin = ctx.can_admin(i.user.id);
        let now = Utc::now().timestamp();

        let lock = parsed.card_id().map(card_lock);
        let _card_guard = match &lock {
            Some(l) => Some(l.lock().await),
            None => None,
        };

        match parsed {
            Action::Option { card_id, idx } => {
                let user_name =
                    member_name(i.member.as_ref().and_then(|m| m.nick.as_deref()), &i.user)
                        .replace(['\n', '\r'], " ");
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::apply_option_click(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            idx,
                            user_id,
                            &user_name,
                            is_admin,
                            now,
                        )?)
                    })
                    .await?;
                respond_toggle_outcome(ctx, i, outcome).await?;
            }
            Action::Increment { card_id, idx } | Action::Decrement { card_id, idx } => {
                let delta = if matches!(parsed, Action::Increment { .. }) {
                    1
                } else {
                    -1
                };
                let user_name =
                    member_name(i.member.as_ref().and_then(|m| m.nick.as_deref()), &i.user)
                        .replace(['\n', '\r'], " ");
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::apply_counter_step(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            idx,
                            delta,
                            &user_name,
                        )?)
                    })
                    .await?;
                respond_toggle_outcome(ctx, i, outcome).await?;
            }
            Action::Reset { card_id } => {
                let view =
                    load_card_view_in_scope(ctx, card_id, guild_id, channel_id, Some(message_id))
                        .await?;
                match view {
                    None => {
                        tell_ephemeral(ctx, i, "This card no longer exists.").await?;
                    }
                    Some(v) if v.card.closed => {
                        tell_ephemeral(ctx, i, "This card is already closed.").await?;
                    }
                    Some(v) if v.card.kind != CardKind::Counter => {
                        tell_ephemeral(ctx, i, "This card cannot be reset.").await?;
                    }
                    Some(v) if user_id != v.card.creator_id && !is_admin => {
                        tell_ephemeral(
                            ctx,
                            i,
                            &format!(
                                "Only <@{}> or a bot admin can reset this counter.",
                                v.card.creator_id
                            ),
                        )
                        .await?;
                    }
                    Some(v) => {
                        i.create_response(
                            ctx,
                            Response::Message(ui::render_reset_confirm_ephemeral(&v.card)),
                        )
                        .await?;
                    }
                }
            }
            Action::ResetConfirm { card_id } => {
                let user_name =
                    member_name(i.member.as_ref().and_then(|m| m.nick.as_deref()), &i.user)
                        .replace(['\n', '\r'], " ");
                // Confirmation comes from an ephemeral message, so verify guild+channel and
                // omit `expected_message` (then edit the original public card by its saved message_id).
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::reset_counter(
                            conn, card_id, guild_id, channel_id, None, user_id, is_admin,
                            &user_name,
                        )?)
                    })
                    .await?;
                match outcome {
                    CloseOutcome::Closed(view) => {
                        if let Some(msg_id) = view.card.message_id {
                            let card = ui::render_card(&view);
                            if let Err(err) = card
                                .edit(
                                    &ctx.http,
                                    ChannelId::new(view.card.channel_id),
                                    MessageId::new(msg_id),
                                )
                                .await
                            {
                                warn!(card_id, "couldn't edit reset counter card: {err:#}");
                            }
                        }
                        let done = Draft::new()
                            .content("🔄 Counter reset to 0.")
                            .components(Vec::new())
                            .allowed_mentions(no_pings());
                        i.create_response(ctx, Response::UpdateMessage(done))
                            .await?;
                    }
                    CloseOutcome::NotFound => {
                        let done = Draft::new()
                            .content("This card no longer exists.")
                            .components(Vec::new());
                        i.create_response(ctx, Response::UpdateMessage(done))
                            .await?;
                    }
                    CloseOutcome::AlreadyClosed => {
                        let done = Draft::new()
                            .content("This card is already closed.")
                            .components(Vec::new());
                        i.create_response(ctx, Response::UpdateMessage(done))
                            .await?;
                    }
                    CloseOutcome::NotAuthorized { creator_id } => {
                        let done = Draft::new()
                            .content(format!(
                                "Only <@{creator_id}> or a bot admin can reset this counter."
                            ))
                            .components(Vec::new())
                            .allowed_mentions(no_pings());
                        i.create_response(ctx, Response::UpdateMessage(done))
                            .await?;
                    }
                }
            }
            Action::ResetCancel { .. } => {
                let done = Draft::new()
                    .content("Reset cancelled.")
                    .components(Vec::new());
                i.create_response(ctx, Response::UpdateMessage(done))
                    .await?;
            }
            Action::PrevPage { card_id }
            | Action::NextPage { card_id }
            | Action::ToggleReveal { card_id } => {
                let nav = match parsed {
                    Action::PrevPage { .. } => RevealNav::Prev,
                    Action::NextPage { .. } => RevealNav::Next,
                    _ => RevealNav::ToggleReveal,
                };
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::apply_reveal_nav(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            nav,
                        )?)
                    })
                    .await?;
                respond_toggle_outcome(ctx, i, outcome).await?;
            }
            Action::JumpPage { card_id } => {
                let Some(page_idx) = i.values.first().and_then(|v| v.parse::<usize>().ok()) else {
                    tell_ephemeral(ctx, i, "Pick a valid page number.").await?;
                    return Ok(());
                };
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::apply_reveal_nav(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            RevealNav::GoToPage(page_idx),
                        )?)
                    })
                    .await?;
                respond_toggle_outcome(ctx, i, outcome).await?;
            }
            Action::Peek { card_id } => {
                let view =
                    load_card_view_in_scope(ctx, card_id, guild_id, channel_id, Some(message_id))
                        .await?;
                match view {
                    Some(v) if v.card.kind == CardKind::Reveal => {
                        i.create_response(
                            ctx,
                            Response::Message(ui::render_peek_ephemeral(&v.card)),
                        )
                        .await?;
                    }
                    _ => {
                        tell_ephemeral(ctx, i, "This card no longer exists.").await?;
                    }
                }
            }
            Action::DashPage { page } => {
                let cards = ctx
                    .db
                    .read(move |conn| Ok(store::list_cards(conn, guild_id, channel_id, true, 50)?))
                    .await?;
                let draft = ui::render_dashboard_list(&cards, page, None, user_id, is_admin, None);
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
            }
            Action::DashSelect { page } => {
                let selected_id = i.values.first().and_then(|v| v.parse::<i64>().ok());
                let cards = ctx
                    .db
                    .read(move |conn| Ok(store::list_cards(conn, guild_id, channel_id, true, 50)?))
                    .await?;
                let selected = selected_id.and_then(|id| cards.iter().find(|c| c.id == id));
                let draft =
                    ui::render_dashboard_list(&cards, page, selected, user_id, is_admin, None);
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
            }
            Action::DashClose { card_id, page } => {
                let scope_channel = if guild_id.is_some() {
                    None
                } else {
                    Some(channel_id)
                };
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::close_card_in_scope(
                            conn,
                            card_id,
                            guild_id,
                            scope_channel,
                            user_id,
                            is_admin,
                            now,
                        )?)
                    })
                    .await?;
                let note = match outcome {
                    CloseOutcome::Closed(view) => {
                        if let Some(mid) = view.card.message_id {
                            let _ = ui::render_card(&view)
                                .edit(
                                    &ctx.http,
                                    ChannelId::new(view.card.channel_id),
                                    MessageId::new(mid),
                                )
                                .await;
                        }
                        format!("🔒 Closed card #{card_id}.")
                    }
                    CloseOutcome::AlreadyClosed => format!("Card #{card_id} is already closed."),
                    CloseOutcome::NotAuthorized { creator_id } => {
                        format!("Only <@{creator_id}> or a bot admin can close card #{card_id}.")
                    }
                    CloseOutcome::NotFound => format!("Card #{card_id} no longer exists."),
                };
                let cards = ctx
                    .db
                    .read(move |conn| Ok(store::list_cards(conn, guild_id, channel_id, true, 50)?))
                    .await?;
                let selected = cards.iter().find(|c| c.id == card_id);
                let draft = ui::render_dashboard_list(
                    &cards,
                    page,
                    selected,
                    user_id,
                    is_admin,
                    Some(&note),
                );
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
            }
            Action::DashReopen { card_id, page } => {
                let scope_channel = if guild_id.is_some() {
                    None
                } else {
                    Some(channel_id)
                };
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::reopen_card_in_scope(
                            conn,
                            card_id,
                            guild_id,
                            scope_channel,
                            user_id,
                            is_admin,
                        )?)
                    })
                    .await?;
                let note = match outcome {
                    ReopenOutcome::Reopened(view) => {
                        if let Some(mid) = view.card.message_id {
                            let _ = ui::render_card(&view)
                                .edit(
                                    &ctx.http,
                                    ChannelId::new(view.card.channel_id),
                                    MessageId::new(mid),
                                )
                                .await;
                        }
                        format!("🔓 Reopened card #{card_id}.")
                    }
                    ReopenOutcome::AlreadyOpen => format!("Card #{card_id} is already open."),
                    ReopenOutcome::NotAuthorized { creator_id } => {
                        format!("Only <@{creator_id}> or a bot admin can reopen card #{card_id}.")
                    }
                    ReopenOutcome::NotFound => format!("Card #{card_id} no longer exists."),
                };
                let cards = ctx
                    .db
                    .read(move |conn| Ok(store::list_cards(conn, guild_id, channel_id, true, 50)?))
                    .await?;
                let selected = cards.iter().find(|c| c.id == card_id);
                let draft = ui::render_dashboard_list(
                    &cards,
                    page,
                    selected,
                    user_id,
                    is_admin,
                    Some(&note),
                );
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
            }
            Action::Close { card_id } => {
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::close_card(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            user_id,
                            is_admin,
                            now,
                        )?)
                    })
                    .await?;
                match outcome {
                    CloseOutcome::Closed(view) => {
                        info!(card_id, user_id, "closed interactive card via button");
                        let card = ui::render_card(&view);
                        i.create_response(ctx, Response::UpdateMessage(card))
                            .await?;
                    }
                    CloseOutcome::NotFound => {
                        tell_ephemeral(ctx, i, "This card no longer exists.").await?;
                    }
                    CloseOutcome::AlreadyClosed => {
                        tell_ephemeral(ctx, i, "This card is already closed.").await?;
                    }
                    CloseOutcome::NotAuthorized { creator_id } => {
                        tell_ephemeral(
                            ctx,
                            i,
                            &format!("Only <@{creator_id}> or a bot admin can close this card."),
                        )
                        .await?;
                    }
                }
            }
            Action::Reopen { card_id } => {
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::reopen_card(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            user_id,
                            is_admin,
                        )?)
                    })
                    .await?;
                match outcome {
                    ReopenOutcome::Reopened(view) => {
                        info!(card_id, user_id, "reopened interactive card via button");
                        let card = ui::render_card(&view);
                        i.create_response(ctx, Response::UpdateMessage(card))
                            .await?;
                    }
                    ReopenOutcome::NotFound => {
                        tell_ephemeral(ctx, i, "This card no longer exists.").await?;
                    }
                    ReopenOutcome::AlreadyOpen => {
                        tell_ephemeral(ctx, i, "This card is already open.").await?;
                    }
                    ReopenOutcome::NotAuthorized { creator_id } => {
                        tell_ephemeral(
                            ctx,
                            i,
                            &format!("Only <@{creator_id}> or a bot admin can reopen this card."),
                        )
                        .await?;
                    }
                }
            }
            Action::MyVote { card_id } => {
                let view =
                    load_card_view_in_scope(ctx, card_id, guild_id, channel_id, Some(message_id))
                        .await?;
                match view {
                    Some(v) => {
                        i.create_response(
                            ctx,
                            Response::Message(ui::render_my_vote_ephemeral(&v, user_id)),
                        )
                        .await?;
                    }
                    None => {
                        tell_ephemeral(ctx, i, "This card no longer exists.").await?;
                    }
                }
            }
            Action::Voters { card_id } => {
                let view =
                    load_card_view_in_scope(ctx, card_id, guild_id, channel_id, Some(message_id))
                        .await?;
                match view {
                    Some(v) if v.card.anonymous => {
                        tell_ephemeral(ctx, i, "This poll is anonymous.").await?;
                    }
                    Some(v) => {
                        i.create_response(ctx, Response::Message(ui::render_voters_ephemeral(&v)))
                            .await?;
                    }
                    None => {
                        tell_ephemeral(ctx, i, "This card no longer exists.").await?;
                    }
                }
            }
        }
        Ok(())
    }
}

async fn load_card_view_in_scope(
    ctx: &BotCtx,
    card_id: i64,
    guild_id: Option<u64>,
    channel_id: u64,
    message_id: Option<u64>,
) -> Result<Option<store::CardView>> {
    match ctx
        .db
        .read(move |conn| {
            Ok(store::read_card_view_in_scope(
                conn, card_id, guild_id, channel_id, message_id,
            )?)
        })
        .await?
    {
        store::ReadCardScope::NotFound => Ok(None),
        store::ReadCardScope::Found(view) => Ok(Some(*view)),
        store::ReadCardScope::NeedsBind => {
            ctx.db
                .call(move |conn| {
                    Ok(store::get_card_view_in_scope(
                        conn, card_id, guild_id, channel_id, message_id,
                    )?)
                })
                .await
        }
    }
}

async fn respond_toggle_outcome(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    outcome: ToggleOutcome,
) -> Result<()> {
    match outcome {
        ToggleOutcome::Updated(view) => {
            let card = ui::render_card(&view);
            i.create_response(ctx, Response::UpdateMessage(card))
                .await?;
        }
        ToggleOutcome::NotFound => {
            tell_ephemeral(ctx, i, "This card no longer exists.").await?;
        }
        ToggleOutcome::Closed => {
            tell_ephemeral(ctx, i, "This card is already closed.").await?;
        }
        ToggleOutcome::InvalidOption => {
            tell_ephemeral(ctx, i, "That option is no longer valid.").await?;
        }
        ToggleOutcome::OptionFull {
            option_label,
            limit,
        } => {
            tell_ephemeral(
                ctx,
                i,
                &format!("**{option_label}** is full ({limit}/{limit})."),
            )
            .await?;
        }
        ToggleOutcome::ClaimedByOther {
            item_label,
            claimant_name,
            ..
        } => {
            let safe_claimant = ui::escape_markdown(&claimant_name);
            tell_ephemeral(
                ctx,
                i,
                &format!(
                    "**{item_label}** is already claimed by **{safe_claimant}**. Only they, the card creator, or an admin can release it."
                ),
            )
            .await?;
        }
    }
    Ok(())
}

async fn tell_ephemeral(ctx: &BotCtx, i: &ComponentInteraction, text: &str) -> Result<()> {
    let draft = Draft::new()
        .content(text)
        .allowed_mentions(no_pings())
        .ephemeral();
    i.create_response(ctx, Response::Message(draft)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn card_lock_reuses_same_mutex_per_id_and_releases_when_dropped() {
        let a = card_lock(99_001);
        let b = card_lock(99_001);
        let c = card_lock(99_002);
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));

        let guard = a.lock().await;
        assert!(b.try_lock().is_err());
        drop(guard);
        assert!(b.try_lock().is_ok());
    }
}
