//! Interactive Discord UI cards: live polls, event RSVPs, and claimable checklists
//! rendered with Discord Components V2 and persisted in SQLite.
//!
//! - `store.rs`: SQLite tables, migrations, and atomic vote/RSVP/claim/close queries
//! - `ui.rs`: pure Components V2 card builders and custom ID helpers
//! - `tools.rs`: chat tools (`create_interactive_card`, `close_interactive_card`)

mod store;
mod tools;
mod ui;

use anyhow::bail;
use async_trait::async_trait;
use chrono::Utc;
use tracing::info;

use self::store::{CloseOutcome, RevealNav, ToggleOutcome};
use self::ui::Action;
use crate::ai::ToolDef;
use crate::core::{
    Asker, BotCtx, ComponentInteraction, Feature, Respond as _, Response, Result, Stat,
};
use crate::util::discord::{Draft, member_name, no_pings};

pub struct Cards;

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
            tools::CREATE_TOOL => Some("🗂️ Creating an interactive card…"),
            tools::CLOSE_TOOL => Some("🔒 Closing the interactive card…"),
            _ => None,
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
        let stats = ctx.db.call(|conn| Ok(store::stats(conn)?)).await?;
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
        let is_admin = ctx.is_admin(i.user.id);
        let now = Utc::now().timestamp();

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
                        tell_ephemeral(
                            ctx,
                            i,
                            &format!(
                                "**{item_label}** is already claimed by **{claimant_name}**. Only they, the card creator, or an admin can release it."
                            ),
                        )
                        .await?;
                    }
                }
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
                let user_name =
                    member_name(i.member.as_ref().and_then(|m| m.nick.as_deref()), &i.user)
                        .replace(['\n', '\r'], " ");
                let outcome = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::reset_counter(
                            conn,
                            card_id,
                            guild_id,
                            channel_id,
                            Some(message_id),
                            user_id,
                            is_admin,
                            &user_name,
                        )?)
                    })
                    .await?;
                match outcome {
                    CloseOutcome::Closed(view) => {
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
                            &format!("Only <@{creator_id}> or a bot admin can reset this counter."),
                        )
                        .await?;
                    }
                }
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
        }
        Ok(())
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
            tell_ephemeral(
                ctx,
                i,
                &format!(
                    "**{item_label}** is already claimed by **{claimant_name}**. Only they, the card creator, or an admin can release it."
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
