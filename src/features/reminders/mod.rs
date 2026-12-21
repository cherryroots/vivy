//! Reminders: "@Vivy remind me in 2h to check the oven".
//!
//! This file only wires the feature into the bot. The pieces live next to it:
//!
//! - `store.rs`: the tables and queries
//! - `scheduler.rs`: the background task that delivers reminders
//! - `commands.rs`: `/reminders` and `/timezone`
//! - `ui.rs`: message texts, buttons, paginated V2 manager, and timezone quick-pick
//! - `tools.rs`: create, list and cancel reminders from chat
//!
//! Time parsing lives in `crate::util::schedule` (shared with `routines`).

mod commands;
mod scheduler;
pub mod store;
mod tools;
pub mod ui;

use std::sync::Arc;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use chrono::Utc;
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Notify;
use tracing::{info, warn};
use twilight_model::guild::PremiumTier;

use self::store::{Image, NewReminder, Reschedule, Summary};
use self::ui::Action;
use crate::ai::{ToolConcurrency, ToolDef};
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, Mention, ModalInteraction, Respond as _, Response, Result, Stat,
    settings, user_error,
};
use crate::util::discord::{Draft, Message, UserId, no_pings};
use crate::util::media::download;
use crate::util::schedule::{self as parse, Repeat, When};

#[derive(Default)]
pub struct Reminders {
    /// Wakes the scheduler when a reminder is added or deleted.
    wake: Arc<Notify>,
}

fn reminders_tab() -> DashboardTab {
    DashboardTab {
        key: "reminders",
        emoji: "⏰",
        label: "Reminders",
        order: 10,
        group: DashboardGroup::Personal,
    }
}

fn timezone_tab() -> DashboardTab {
    DashboardTab {
        key: "timezone",
        emoji: "🌍",
        label: "Timezone",
        order: 50,
        group: DashboardGroup::Personal,
    }
}

#[async_trait]
impl Feature for Reminders {
    fn name(&self) -> &'static str {
        "reminders"
    }

    fn commands(&self) -> Vec<Command> {
        vec![commands::timezone()]
    }

    fn dashboard_tabs(&self, _ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        vec![reminders_tab(), timezone_tab()]
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        let uid = req.user.get();
        let list = ctx
            .db
            .read(move |conn| Ok(store::list_pending(conn, uid)?))
            .await?;
        let rem_detail = if list.is_empty() {
            "No pending reminders".to_string()
        } else {
            format!("{} pending · next <t:{}:R>", list.len(), list[0].fire_at)
        };
        let saved_zone = settings::timezone(&ctx.db, req.user).await?;
        let tz_detail = match saved_zone {
            Some(tz) => format!(
                "{} ({})",
                tz.name(),
                Utc::now().with_timezone(&tz).format("%H:%M")
            ),
            None => "Not set (using UTC)".to_string(),
        };
        Ok(vec![
            DashboardSummary {
                tab: reminders_tab(),
                detail: rem_detail,
            },
            DashboardSummary {
                tab: timezone_tab(),
                detail: tz_detail,
            },
        ])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        match tab {
            "reminders" => Ok(Some(render_list(ctx, req.user, 0, None).await?)),
            "timezone" => {
                let saved = settings::timezone(&ctx.db, req.user).await?;
                Ok(Some(ui::timezone_dashboard_draft(
                    saved,
                    Utc::now(),
                    None,
                    true,
                )))
            }
            _ => Ok(None),
        }
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn mention_prefixes(&self) -> &'static [&'static str] {
        &["remind me", "reminder", "remind"]
    }

    fn tools(&self) -> Vec<ToolDef> {
        tools::defs()
    }

    fn tool_status(&self, tool: &str, args: &serde_json::Value) -> Option<&'static str> {
        let action = match tool {
            "reminders" => args["action"].as_str().unwrap_or("list"),
            "create_reminder" => "create",
            "edit_reminder" => "edit",
            "cancel_reminder" => "cancel",
            _ => "list",
        };
        match action {
            "create" => Some("⏰ Setting a reminder…"),
            "edit" => Some("⏰ Changing a reminder…"),
            "cancel" => Some("⏰ Cancelling a reminder…"),
            _ => Some("⏰ Checking reminders…"),
        }
    }

    fn tool_concurrency(&self, tool: &str, args: &serde_json::Value) -> ToolConcurrency {
        let is_list = tool == "list_reminders"
            || (tool == "reminders"
                && matches!(
                    args.get("action").and_then(serde_json::Value::as_str),
                    Some("list" | "list_reminders")
                ));
        if is_list {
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
        let (changed, text) = tools::run(ctx, asker, name, args).await?;
        if changed {
            self.wake.notify_one();
        }
        Ok(text)
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let stats = ctx.db.read(|conn| Ok(store::stats(conn)?)).await?;
        let mut lines = vec![Stat::new("Pending", stats.pending)];
        if let Some(next) = stats.next_fire_at {
            lines.push(Stat::new("Next", format!("<t:{next}:R>")));
        }
        lines.push(Stat::new("Sent this week", stats.sent_this_week));
        if stats.failing > 0 {
            lines.push(Stat::new("Failing to send", stats.failing));
        }
        Ok(lines)
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        scheduler::spawn(ctx, self.wake.clone());
        Ok(())
    }

    /// "@Vivy remind me in 2h to check the oven": `rest` is "in 2h to check the oven".
    ///
    /// When no reminder can be made from it ("remind me what the movie was called", a time
    /// that has passed, no text), the message goes to chat instead, which can answer it or
    /// help set the reminder up with its reminder tools.
    async fn on_mention(&self, ctx: &BotCtx, msg: &Message, rest: &str) -> Result<Mention> {
        let parsed = match parse::parse_reminder(rest) {
            Ok(parsed) if !parsed.message.is_empty() => parsed,
            Ok(_) => {
                info!("no reminder text; passing the mention on");
                return Ok(Mention::PassOn);
            }
            Err(err) => {
                info!("not a reminder ({err}); passing the mention on");
                return Ok(Mention::PassOn);
            }
        };
        if parsed.message.chars().count() > ui::MAX_REMINDER_MESSAGE_CHARS {
            return Err(user_error(format!(
                "Reminder text is too long (max {} characters).",
                ui::MAX_REMINDER_MESSAGE_CHARS
            )));
        }
        let saved_zone = settings::timezone(&ctx.db, msg.author.id).await?;
        let home = saved_zone.unwrap_or(Tz::UTC);
        let fire_at = match parse::resolve(&parsed.when, Utc::now(), home) {
            Ok(at) => at.timestamp(),
            Err(err) => {
                info!("can't set that reminder ({err}); passing the mention on");
                return Ok(Mention::PassOn);
            }
        };

        // Only keep what the bot can upload again in this server, and stay within the
        // per-reminder storage budget.
        let tier = msg
            .guild_id
            .and_then(|id| ctx.cache.guild(id).map(|guild| guild.premium_tier()));
        let (images, skipped, hit_storage_limit) = download_images(msg, upload_limit(tier)).await;
        let new = NewReminder {
            user_id: msg.author.id.get(),
            channel_id: msg.channel_id.get(),
            guild_id: msg.guild_id.map(|g| g.get()),
            message: parsed.message.clone(),
            fire_at,
            created_at: Utc::now().timestamp(),
            source_message_id: Some(msg.id.get()),
            missing_images: skipped.len() as u32,
            images,
            repeat: match &parsed.when {
                When::Every(repeat) => Some(parse::describe_repeat(repeat, home)),
                _ => None,
            },
        };
        let repeat = new.repeat.clone();
        let image_count = new.images.len();
        let id = ctx
            .db
            .call(move |conn| Ok(store::add(conn, &new)?))
            .await
            .context("saving the reminder")?;
        self.wake.notify_one();
        info!(reminder = id, "reminder set for <t:{fire_at}:f>");

        // Mention /timezone when a clock time was read as UTC only because nothing was set.
        let zone_hint = saved_zone.is_none()
            && matches!(
                parsed.when,
                When::At { zone: None, .. } | When::Every(Repeat { zone: None, .. })
            );
        let repeat_text = repeat
            .as_deref()
            .map(|saved| parse::repeat_for_display(saved, home));
        let reply = Draft::new()
            .content(ui::confirmation(
                fire_at,
                &parsed.message,
                repeat_text.as_deref(),
                zone_hint,
                image_count,
                &skipped,
                hit_storage_limit,
            ))
            .components(vec![ui::cancel_button(id)])
            .reply_to(msg.id)
            .allowed_mentions(no_pings());
        reply.send(&ctx.http, msg.channel_id).await?;
        Ok(Mention::Handled)
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        match Action::parse(action) {
            Some(Action::Delete) => self.select_detail(ctx, i, 0).await,
            Some(Action::Page { page }) => {
                let draft = render_list(ctx, i.user.id, page, None).await?;
                i.create_response(ctx, Response::UpdateMessage(draft))
                    .await?;
                Ok(())
            }
            Some(Action::Select { page }) => self.select_detail(ctx, i, page).await,
            Some(Action::Detail { id, page }) => {
                self.show_detail(ctx, i, id, page, None, false).await
            }
            Some(Action::DetailEdit { id, page }) => self.open_edit_modal(ctx, i, id, page).await,
            Some(Action::DetailDelay { id, page }) => self.delay_one_hour(ctx, i, id, page).await,
            Some(Action::DetailDeleteAsk { id, page }) => {
                self.show_detail(ctx, i, id, page, None, true).await
            }
            Some(Action::DetailDeleteConfirm { id, page }) => {
                self.confirm_delete(ctx, i, id, page).await
            }
            Some(Action::Cancel { id }) => self.cancel(ctx, i, id, false).await,
            Some(Action::CancelSnooze { id }) => self.cancel(ctx, i, id, true).await,
            Some(Action::StopRepeat { id, next }) => self.stop_repeat(ctx, i, id, next).await,
            Some(Action::PickTimezone) => self.pick_timezone(ctx, i).await,
            Some(Action::PickDashboardTimezone) => self.pick_dashboard_timezone(ctx, i).await,
            Some(Action::OpenTimezoneModal) => {
                let current = settings::timezone(&ctx.db, i.user.id).await?;
                i.create_response(ctx, Response::Modal(ui::timezone_modal(current)))
                    .await?;
                Ok(())
            }
            Some(Action::NewModal) => {
                i.create_response(ctx, Response::Modal(ui::create_modal()))
                    .await?;
                Ok(())
            }
            Some(Action::Snooze { id, minutes }) => {
                let until = Utc::now().timestamp() + minutes * 60;
                self.snooze(ctx, i.user.id, id, until).await?;
                let stop_next = extract_stop_repeat_next(&i.message.components, id);
                i.create_response(
                    ctx,
                    snoozed_update(&i.message.content, id, until, stop_next),
                )
                .await?;
                Ok(())
            }
            Some(Action::AskSnooze { id }) => {
                // Checked before the modal opens, so nobody types a time for nothing.
                self.snoozable(ctx, i.user.id, id).await?;
                i.create_response(ctx, Response::Modal(ui::snooze_modal(id)))
                    .await?;
                Ok(())
            }
            Some(Action::SnoozeTo { .. })
            | Some(Action::EditModal { .. })
            | Some(Action::SetTimezoneModal)
            | Some(Action::CreateModal)
            | None => {
                bail!("unknown action {action:?}")
            }
        }
    }

    async fn on_modal(&self, ctx: &BotCtx, i: &ModalInteraction, action: &str) -> Result<()> {
        match Action::parse(action) {
            Some(Action::SnoozeTo { id }) => {
                // The typed time, read like the time of a reminder, in the user's timezone.
                let typed = i.first_value().unwrap_or_default();
                let when = parse::parse_when(typed).map_err(user_error)?;
                if matches!(when, When::Every(_)) {
                    return Err(user_error(
                        "A snooze happens once. Set a new reminder for something that repeats.",
                    ));
                }
                let zone = settings::timezone(&ctx.db, i.user.id).await?;
                let until = parse::resolve(&when, Utc::now(), zone.unwrap_or(Tz::UTC))
                    .map_err(user_error)?
                    .timestamp();
                self.snooze(ctx, i.user.id, id, until).await?;
                let original = i.message.as_ref().map_or("", |m| m.content.as_str());
                let stop_next = i
                    .message
                    .as_ref()
                    .and_then(|m| extract_stop_repeat_next(&m.components, id));
                i.create_response(ctx, snoozed_update(original, id, until, stop_next))
                    .await?;
                Ok(())
            }
            Some(Action::EditModal { id, page }) => self.submit_edit_modal(ctx, i, id, page).await,
            Some(Action::SetTimezoneModal) => self.submit_timezone_modal(ctx, i).await,
            Some(Action::CreateModal) => self.submit_create_modal(ctx, i).await,
            _ => bail!("unknown modal {action:?}"),
        }
    }
}

impl Reminders {
    /// Deletes a pending reminder of `user` and wakes the scheduler. Returns whether there
    /// was one to delete.
    async fn remove(&self, ctx: &BotCtx, id: i64, user: UserId) -> Result<bool> {
        let user = user.get();
        let deleted = ctx
            .db
            .call(move |conn| Ok(store::delete_pending(conn, id, user)?))
            .await?;
        self.wake.notify_one();
        Ok(deleted)
    }

    /// Opens the Detail View for the selected reminder from `/reminders`.
    async fn select_detail(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        page: usize,
    ) -> Result<()> {
        let id: i64 = i
            .values
            .first()
            .context("no reminder selected")?
            .parse()
            .map_err(|_| user_error("Invalid reminder selection."))?;
        self.show_detail(ctx, i, id, page, None, false).await
    }

    async fn show_detail(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        page: usize,
        note: Option<&str>,
        confirm_delete: bool,
    ) -> Result<()> {
        let Some(summary) = load_pending_summary(ctx, i.user.id, id).await? else {
            let draft = render_list(
                ctx,
                i.user.id,
                page,
                Some("That reminder has already fired or been deleted."),
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        };
        let user_zone = settings::timezone(&ctx.db, i.user.id).await?;
        let tz_unset = user_zone.is_none();
        let zone = user_zone.unwrap_or(Tz::UTC);
        let draft = ui::detail_draft(&summary, page, note, zone, tz_unset, confirm_delete);
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn open_edit_modal(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        page: usize,
    ) -> Result<()> {
        let Some(summary) = load_pending_summary(ctx, i.user.id, id).await? else {
            return Err(user_error(
                "That reminder has already fired or been deleted.",
            ));
        };
        let zone = settings::timezone(&ctx.db, i.user.id)
            .await?
            .unwrap_or(Tz::UTC);
        i.create_response(ctx, Response::Modal(ui::edit_modal(&summary, page, zone)))
            .await?;
        Ok(())
    }

    async fn submit_edit_modal(
        &self,
        ctx: &BotCtx,
        m: &ModalInteraction,
        id: i64,
        page: usize,
    ) -> Result<()> {
        let Some(summary) = load_pending_summary(ctx, m.user.id, id).await? else {
            let draft = render_list(
                ctx,
                m.user.id,
                page,
                Some("That reminder has already fired or been deleted."),
            )
            .await?;
            m.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        };

        let when_raw = modal_field(m, "when").trim();
        let message_raw = modal_field(m, "message").trim();
        if message_raw.is_empty() {
            return Err(user_error("Reminder message cannot be empty."));
        }
        if message_raw.chars().count() > ui::MAX_REMINDER_MESSAGE_CHARS {
            return Err(user_error(format!(
                "Reminder message is too long (max {} characters).",
                ui::MAX_REMINDER_MESSAGE_CHARS
            )));
        }

        let user_zone = settings::timezone(&ctx.db, m.user.id).await?;
        let tz_unset = user_zone.is_none();
        let home = user_zone.unwrap_or(Tz::UTC);

        let previous_when = ui::editable_when(&summary, home);
        let reschedule = if when_raw.is_empty() || when_raw == previous_when.trim() {
            None
        } else {
            let parsed = parse::parse_when(when_raw).map_err(user_error)?;
            let fire_at = parse::resolve(&parsed, Utc::now(), home)
                .map_err(user_error)?
                .timestamp();
            let repeat = match &parsed {
                When::Every(repeat) => Some(parse::describe_repeat(repeat, home)),
                _ => None,
            };
            Some(Reschedule { fire_at, repeat })
        };

        let user_id = m.user.id.get();
        let new_message = message_raw.to_string();
        let updated = ctx
            .db
            .call(move |conn| {
                edit_pending_owned(conn, id, user_id, Some(&new_message), reschedule.as_ref())
            })
            .await?;

        if !updated {
            let draft = render_list(
                ctx,
                m.user.id,
                page,
                Some("That reminder has already fired or been deleted."),
            )
            .await?;
            m.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        }

        self.wake.notify_one();
        let draft = match load_pending_summary(ctx, m.user.id, id).await? {
            Some(fresh) => ui::detail_draft(
                &fresh,
                page,
                Some("✏️ Reminder updated."),
                home,
                tz_unset,
                false,
            ),
            None => render_list(ctx, m.user.id, page, Some("✏️ Reminder updated.")).await?,
        };
        m.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn submit_create_modal(&self, ctx: &BotCtx, m: &ModalInteraction) -> Result<()> {
        let when_raw = modal_field(m, "when").trim();
        let message_raw = modal_field(m, "message").trim();
        if when_raw.is_empty() {
            return Err(user_error("Enter when you'd like to be reminded."));
        }
        if message_raw.is_empty() {
            return Err(user_error("Reminder message cannot be empty."));
        }
        if message_raw.chars().count() > ui::MAX_REMINDER_MESSAGE_CHARS {
            return Err(user_error(format!(
                "Reminder message is too long (max {} characters).",
                ui::MAX_REMINDER_MESSAGE_CHARS
            )));
        }
        let user_zone = settings::timezone(&ctx.db, m.user.id).await?;
        let home = user_zone.unwrap_or(Tz::UTC);
        let parsed = parse::parse_when(when_raw).map_err(user_error)?;
        let now = Utc::now();
        let fire_at = parse::resolve(&parsed, now, home)
            .map_err(user_error)?
            .timestamp();
        let repeat = match &parsed {
            When::Every(repeat) => Some(parse::describe_repeat(repeat, home)),
            _ => None,
        };
        let new = NewReminder {
            user_id: m.user.id.get(),
            channel_id: m.channel_id.get(),
            guild_id: m.guild_id.map(|g| g.get()),
            message: message_raw.to_string(),
            fire_at,
            created_at: now.timestamp(),
            source_message_id: None,
            missing_images: 0,
            images: Vec::new(),
            repeat,
        };
        ctx.db
            .call(move |conn| Ok(store::add(conn, &new)?))
            .await
            .context("saving the reminder")?;
        self.wake.notify_one();
        let note = format!("✅ Reminder set for <t:{fire_at}:f> (<t:{fire_at}:R>).");
        let draft = render_list(ctx, m.user.id, 0, Some(&note)).await?;
        m.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn delay_one_hour(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        page: usize,
    ) -> Result<()> {
        let Some(summary) = load_pending_summary(ctx, i.user.id, id).await? else {
            let draft = render_list(
                ctx,
                i.user.id,
                page,
                Some("That reminder has already fired or been deleted."),
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        };
        let now = Utc::now().timestamp();
        let new_fire_at = summary.fire_at.max(now) + 3600;
        let reschedule = Reschedule {
            fire_at: new_fire_at,
            repeat: summary.repeat.clone(),
        };
        let user_id = i.user.id.get();
        let updated = ctx
            .db
            .call(move |conn| edit_pending_owned(conn, id, user_id, None, Some(&reschedule)))
            .await?;
        if !updated {
            let draft = render_list(
                ctx,
                i.user.id,
                page,
                Some("That reminder has already fired or been deleted."),
            )
            .await?;
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
            return Ok(());
        }
        self.wake.notify_one();
        self.show_detail(
            ctx,
            i,
            id,
            page,
            Some(&format!("⏰ Moved forward 1 hour to <t:{new_fire_at}:f>.")),
            false,
        )
        .await
    }

    async fn confirm_delete(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        page: usize,
    ) -> Result<()> {
        let deleted = self.remove(ctx, id, i.user.id).await?;
        let note = if deleted {
            "🗑 Reminder deleted."
        } else {
            "That reminder is already gone."
        };
        let draft = render_list(ctx, i.user.id, page, Some(note)).await?;
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn pick_timezone(&self, ctx: &BotCtx, i: &ComponentInteraction) -> Result<()> {
        let raw = i
            .values
            .first()
            .ok_or_else(|| user_error("Pick a timezone from the menu."))?;
        let zone = parse::lookup_zone(raw.trim())
            .ok_or_else(|| user_error(format!("I don't know the timezone \"{raw}\".")))?;
        settings::set_timezone(&ctx.db, i.user.id, zone).await?;
        let response = Draft::new()
            .content(format!(
                "✅ Your timezone is now **{zone}**. {}",
                commands::local_time(zone)
            ))
            .components(Vec::new());
        i.create_response(ctx, Response::UpdateMessage(response))
            .await?;
        Ok(())
    }

    async fn pick_dashboard_timezone(&self, ctx: &BotCtx, i: &ComponentInteraction) -> Result<()> {
        let raw = i
            .values
            .first()
            .ok_or_else(|| user_error("Pick a timezone from the menu."))?;
        let zone = parse::lookup_zone(raw.trim())
            .ok_or_else(|| user_error(format!("I don't know the timezone \"{raw}\".")))?;
        settings::set_timezone(&ctx.db, i.user.id, zone).await?;
        let parent = ctx
            .resolve_thread_parent_async(i.guild_id, i.channel_id, i.thread_parent_id)
            .await;
        let show_dash = ctx.allows_with_parent("dashboard", i.guild_id, i.channel_id, parent);
        let note = format!("✅ Timezone set to **{zone}**.");
        let draft = ui::timezone_dashboard_draft(Some(zone), Utc::now(), Some(&note), show_dash);
        i.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    async fn submit_timezone_modal(&self, ctx: &BotCtx, m: &ModalInteraction) -> Result<()> {
        let typed = m.first_value().unwrap_or_default().trim();
        let zone = parse::lookup_zone(typed).ok_or_else(|| {
            user_error(format!(
                "I don't know the timezone \"{typed}\". Try a zone like `Europe/Oslo`, `America/New_York`, `CET`, or `PST`."
            ))
        })?;
        settings::set_timezone(&ctx.db, m.user.id, zone).await?;
        let parent = ctx
            .resolve_thread_parent_async(m.guild_id, m.channel_id, m.thread_parent_id)
            .await;
        let show_dash = ctx.allows_with_parent("dashboard", m.guild_id, m.channel_id, parent);
        let note = format!("✅ Timezone set to **{zone}**.");
        let draft = ui::timezone_dashboard_draft(Some(zone), Utc::now(), Some(&note), show_dash);
        m.create_response(ctx, Response::UpdateMessage(draft))
            .await?;
        Ok(())
    }

    /// Stops a delivered recurring reminder from firing again by cancelling its newly queued
    /// next occurrence.
    async fn stop_repeat(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        next_fire_at: i64,
    ) -> Result<()> {
        let owner = ctx.db.read(move |conn| Ok(store::owner(conn, id)?)).await?;
        let Some(owner) = owner else {
            return Err(user_error(
                "This reminder is too old to stop from this button. Manage repeating reminders in `/dashboard`.",
            ));
        };
        if owner != i.user.id.get() {
            return Err(user_error(format!(
                "Only <@{owner}> can stop this repeating reminder."
            )));
        }
        let user_id = i.user.id.get();
        let stopped = ctx
            .db
            .call(move |conn| cancel_next_occurrence(conn, id, user_id, next_fire_at))
            .await?;
        if !stopped {
            return Err(user_error(
                "The next occurrence was already cancelled or updated. Check /dashboard.",
            ));
        }
        self.wake.notify_one();
        info!(reminder = id, "stopped repeating reminder");
        let response = Draft::new()
            .content(ui::stopped_repeating(&i.message.content))
            .components(vec![ui::fired_buttons(id, None)])
            .allowed_mentions(no_pings());
        i.create_response(ctx, Response::UpdateMessage(response))
            .await?;
        Ok(())
    }

    /// The Cancel button under "I'll remind you" (or `[Cancel snooze]` after snoozing):
    /// deletes that reminder, if it's still pending and the one pressing it set it.
    async fn cancel(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        id: i64,
        is_snooze: bool,
    ) -> Result<()> {
        let owner = ctx.db.read(move |conn| Ok(store::owner(conn, id)?)).await?;
        if let Some(owner) = owner
            && owner != i.user.id.get()
        {
            return Err(user_error(format!(
                "Only <@{owner}> can cancel this reminder."
            )));
        }
        if !self.remove(ctx, id, i.user.id).await? {
            return Err(user_error(
                "That reminder has already gone out or been deleted. Anything still pending is in /dashboard.",
            ));
        }
        info!(reminder = id, is_snooze, "reminder cancelled");
        let content = if is_snooze {
            ui::snooze_cancelled(&i.message.content)
        } else {
            ui::cancelled(&i.message.content)
        };
        let response = Draft::new()
            .content(content)
            .components(Vec::new())
            .allowed_mentions(no_pings());
        i.create_response(ctx, Response::UpdateMessage(response))
            .await?;
        Ok(())
    }

    /// Checks that `user` can snooze delivered reminder `id`.
    async fn snoozable(&self, ctx: &BotCtx, user: UserId, id: i64) -> Result<()> {
        let owner = ctx
            .db
            .read(move |conn| Ok(store::owner(conn, id)?))
            .await?
            .ok_or_else(|| user_error("This reminder is too old to snooze."))?;
        if owner != user.get() {
            return Err(user_error(format!(
                "Only <@{owner}> can snooze this reminder."
            )));
        }
        Ok(())
    }

    /// A snooze: the same delivered reminder again at `until`. The caller swaps the
    /// buttons for a "snoozed until" line + `[Cancel snooze]`.
    async fn snooze(&self, ctx: &BotCtx, user: UserId, id: i64, until: i64) -> Result<()> {
        self.snoozable(ctx, user, id).await?;
        // Snoozing moves the delivered reminder (images and all) back into the queue. It only
        // works once, so a double press or a retry can't make two reminders.
        let user = user.get();
        let snoozed = ctx
            .db
            .call(move |conn| Ok(store::snooze(conn, id, user, until)?))
            .await?;
        if !snoozed {
            return Err(user_error("This reminder is already snoozed."));
        }
        self.wake.notify_one();
        Ok(())
    }
}

/// Edits a pending reminder owned by `user_id` (regardless of guild/DM scope, used by the
/// ephemeral `/reminders` manager which shows all of the caller's own reminders).
fn edit_pending_owned(
    conn: &Connection,
    id: i64,
    user_id: u64,
    message: Option<&str>,
    when: Option<&Reschedule>,
) -> Result<bool> {
    let guild_id: Option<Option<u64>> = conn
        .query_row(
            "SELECT guild_id FROM reminders WHERE id = ?1 AND user_id = ?2 AND sent_at IS NULL",
            params![id, user_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(guild_id) = guild_id else {
        return Ok(false);
    };
    Ok(store::edit_pending_in_scope(
        conn, id, user_id, guild_id, message, when,
    )?)
}

/// Cancels the queued next occurrence of a delivered recurring reminder `fired_id`.
/// Requires `fired_id` to belong to `user_id` and matches the exact `(channel_id, repeat,
/// message, fire_at)` series so an unrelated recurring reminder at the same timestamp is
/// never deleted.
fn cancel_next_occurrence(
    conn: &Connection,
    fired_id: i64,
    user_id: u64,
    next_fire_at: i64,
) -> Result<bool> {
    let meta: Option<(u64, Option<String>, String)> = conn
        .query_row(
            "SELECT channel_id, repeat, message FROM reminders WHERE id = ?1 AND user_id = ?2",
            params![fired_id, user_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((channel_id, Some(repeat), message)) = meta else {
        return Ok(false);
    };
    let next_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM reminders
             WHERE user_id = ?1 AND channel_id = ?2 AND repeat = ?3 AND message = ?4
               AND sent_at IS NULL AND fire_at = ?5
             ORDER BY id ASC LIMIT 1",
            params![user_id, channel_id, repeat, message, next_fire_at],
            |row| row.get(0),
        )
        .optional()?;
    let Some(next_id) = next_id else {
        return Ok(false);
    };
    Ok(store::delete_pending(conn, next_id, user_id)?)
}

async fn load_pending_summary(ctx: &BotCtx, user: UserId, id: i64) -> Result<Option<Summary>> {
    let uid = user.get();
    let list = ctx
        .db
        .read(move |conn| Ok(store::list_pending(conn, uid)?))
        .await?;
    Ok(list.into_iter().find(|r| r.id == id))
}

async fn render_list(ctx: &BotCtx, user: UserId, page: usize, note: Option<&str>) -> Result<Draft> {
    let uid = user.get();
    let list = ctx
        .db
        .read(move |conn| Ok(store::list_pending(conn, uid)?))
        .await?;
    let user_zone = settings::timezone(&ctx.db, user).await?;
    let tz_unset = user_zone.is_none();
    let zone = user_zone.unwrap_or(Tz::UTC);
    Ok(ui::list_draft(&list, page, note, zone, tz_unset))
}

fn modal_field<'a>(m: &'a ModalInteraction, custom_id: &str) -> &'a str {
    m.inputs
        .iter()
        .find(|(k, _)| k == custom_id)
        .map(|(_, v)| v.as_str())
        .unwrap_or_default()
}

/// Finds the `next` fire timestamp on an existing `🛑 Stop repeating` button in `components`
/// so snoozing a delivered recurring reminder preserves the ability to stop future occurrences.
fn extract_stop_repeat_next(
    components: &[twilight_model::channel::message::component::Component],
    reminder_id: i64,
) -> Option<i64> {
    use twilight_model::channel::message::component::Component;
    for comp in components {
        if let Component::ActionRow(row) = comp {
            for item in &row.components {
                if let Component::Button(btn) = item
                    && let Some(cid) = btn.custom_id.as_deref()
                    && let Some(rest) = cid.strip_prefix("reminders:")
                    && let Some(Action::StopRepeat { id, next }) = Action::parse(rest)
                    && id == reminder_id
                {
                    return Some(next);
                }
            }
        }
    }
    None
}

/// The delivered reminder after a snooze: its buttons swapped for a "snoozed until" line
/// plus `[Cancel snooze]` (and `🛑 Stop repeating` if it was a recurring reminder).
fn snoozed_update(original: &str, id: i64, until: i64, stop_repeat_next: Option<i64>) -> Response {
    let response = Draft::new()
        .content(ui::snoozed(original, until))
        .components(vec![ui::cancel_snooze_button(id, stop_repeat_next)])
        .allowed_mentions(no_pings());
    Response::UpdateMessage(response)
}

/// The biggest file the bot can upload in a server with this boost level, in bytes.
/// DMs (`None`) get the base limit.
fn upload_limit(tier: Option<PremiumTier>) -> u64 {
    const MIB: u64 = 1024 * 1024;
    match tier {
        Some(PremiumTier::Tier2) => 50 * MIB,
        Some(PremiumTier::Tier3) => 100 * MIB,
        // Raised from 10 MiB for bots in September 2026.
        _ => 20 * MIB,
    }
}

/// Maximum total image bytes stored in SQLite for a single reminder across all attachments.
const MAX_TOTAL_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachmentFit {
    /// Fits within both the server upload limit and the remaining per-reminder budget.
    /// Holds the maximum bytes `download` may read for this file.
    Fit(u64),
    /// Bigger than the server's per-file upload limit.
    TooBigForServer,
    /// Would push this reminder past [`MAX_TOTAL_IMAGE_BYTES`].
    OverTotalLimit,
}

fn attachment_fit(
    size: u64,
    per_file_limit: u64,
    used_bytes: u64,
    total_limit: u64,
) -> AttachmentFit {
    if size > per_file_limit {
        return AttachmentFit::TooBigForServer;
    }
    let remaining = total_limit.saturating_sub(used_bytes);
    if size > remaining {
        return AttachmentFit::OverTotalLimit;
    }
    AttachmentFit::Fit(per_file_limit.min(remaining))
}

/// Downloads the images (and videos) attached to the message. Returns them, the names of
/// the ones that couldn't be kept (bigger than `max_bytes`, past the 25 MiB total budget,
/// or failed to download), and whether the per-reminder total budget was hit.
async fn download_images(msg: &Message, max_bytes: u64) -> (Vec<Image>, Vec<String>, bool) {
    let mut images = Vec::new();
    let mut skipped = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut hit_total_limit = false;
    // Discord only sets a width on images and videos.
    for attachment in msg.attachments.iter().filter(|a| a.width.is_some()) {
        let limit = match attachment_fit(
            attachment.size,
            max_bytes,
            total_bytes,
            MAX_TOTAL_IMAGE_BYTES,
        ) {
            AttachmentFit::Fit(limit) => limit,
            AttachmentFit::TooBigForServer => {
                skipped.push(attachment.filename.clone());
                continue;
            }
            AttachmentFit::OverTotalLimit => {
                hit_total_limit = true;
                skipped.push(attachment.filename.clone());
                continue;
            }
        };
        match download(&attachment.url, limit as usize).await {
            Ok(data) => {
                total_bytes = total_bytes.saturating_add(data.len() as u64);
                images.push(Image {
                    filename: attachment.filename.clone(),
                    data,
                });
            }
            Err(err) => {
                warn!("couldn't download {}: {err:#}", attachment.filename);
                skipped.push(attachment.filename.clone());
            }
        }
    }
    (images, skipped, hit_total_limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_limit_follows_boosts() {
        let mib = 1024 * 1024;
        assert_eq!(upload_limit(None), 20 * mib);
        assert_eq!(upload_limit(Some(PremiumTier::Tier1)), 20 * mib);
        assert_eq!(upload_limit(Some(PremiumTier::Tier2)), 50 * mib);
        assert_eq!(upload_limit(Some(PremiumTier::Tier3)), 100 * mib);
    }

    #[test]
    fn total_image_budget_caps_attachments() {
        let mib = 1024 * 1024;
        let total = MAX_TOTAL_IMAGE_BYTES;
        // Two 10 MiB files fit in 25 MiB; a third 10 MiB file hits the total cap.
        assert_eq!(
            attachment_fit(10 * mib, 20 * mib, 0, total),
            AttachmentFit::Fit(20 * mib)
        );
        assert_eq!(
            attachment_fit(10 * mib, 20 * mib, 10 * mib, total),
            AttachmentFit::Fit(15 * mib)
        );
        assert_eq!(
            attachment_fit(10 * mib, 20 * mib, 20 * mib, total),
            AttachmentFit::OverTotalLimit
        );
        // A 5 MiB file still fits in the remaining 5 MiB.
        assert_eq!(
            attachment_fit(5 * mib, 20 * mib, 20 * mib, total),
            AttachmentFit::Fit(5 * mib)
        );
        // On a boosted server (50 MiB upload limit), a 30 MiB file still hits the 25 MiB cap.
        assert_eq!(
            attachment_fit(30 * mib, 50 * mib, 0, total),
            AttachmentFit::OverTotalLimit
        );
        // On a normal server (20 MiB upload limit), a 22 MiB file hits the server limit first.
        assert_eq!(
            attachment_fit(22 * mib, 20 * mib, 0, total),
            AttachmentFit::TooBigForServer
        );
    }

    #[test]
    fn cancel_next_occurrence_stops_matching_repeat_only() {
        let mut conn = crate::core::db::test_connection("reminders", store::MIGRATIONS);
        let first_id = store::add(
            &mut conn,
            &NewReminder {
                user_id: 7,
                channel_id: 99,
                guild_id: Some(1),
                message: "take meds".into(),
                fire_at: 1000,
                created_at: 500,
                source_message_id: None,
                missing_images: 0,
                images: Vec::new(),
                repeat: Some("every day at 9:00 UTC".into()),
            },
        )
        .unwrap();
        let fired = store::get(&conn, first_id).unwrap().unwrap();
        assert!(store::mark_sent(&conn, first_id, 1000, 1000).unwrap());
        let next_fire_at = 1000 + 86_400;
        let _next_id = store::repeat(&conn, &fired, next_fire_at).unwrap();

        assert!(cancel_next_occurrence(&conn, first_id, 7, next_fire_at).unwrap());
        assert!(store::list_pending(&conn, 7).unwrap().is_empty());
        // Calling a second time returns false cleanly.
        assert!(!cancel_next_occurrence(&conn, first_id, 7, next_fire_at).unwrap());
    }

    #[test]
    fn snoozed_update_attaches_cancel_snooze_button() {
        let Response::UpdateMessage(draft) = snoozed_update("hello", 42, 1_800_000_000, None)
        else {
            panic!("expected UpdateMessage");
        };
        let json = serde_json::to_value(&draft).unwrap();
        assert!(
            json["content"]
                .as_str()
                .unwrap()
                .ends_with("-# 😴 Snoozed until <t:1800000000:f>")
        );
        let btns = json["components"][0]["components"].as_array().unwrap();
        assert_eq!(btns.len(), 1);
        assert_eq!(btns[0]["label"].as_str(), Some("Cancel snooze"));
        assert_eq!(
            btns[0]["custom_id"].as_str(),
            Some("reminders:cancelsnooze:42")
        );

        let Response::UpdateMessage(rec_draft) =
            snoozed_update("hello", 42, 1_800_000_000, Some(1_800_086_400))
        else {
            panic!("expected UpdateMessage");
        };
        let rjson = serde_json::to_value(&rec_draft).unwrap();
        let rbtns = rjson["components"][0]["components"].as_array().unwrap();
        assert_eq!(rbtns.len(), 2);
        assert_eq!(rbtns[0]["label"].as_str(), Some("Cancel snooze"));
        assert_eq!(rbtns[1]["label"].as_str(), Some("🛑 Stop repeating"));
        assert_eq!(
            rbtns[1]["custom_id"].as_str(),
            Some("reminders:stoprepeat:42:1800086400")
        );
    }

    #[test]
    fn dashboard_tabs_descriptor_matches_reminders_and_timezone() {
        let tabs = [reminders_tab(), timezone_tab()];
        assert_eq!(tabs[0].key, "reminders");
        assert_eq!(tabs[0].order, 10);
        assert_eq!(tabs[0].group, DashboardGroup::Personal);
        assert_eq!(tabs[1].key, "timezone");
        assert_eq!(tabs[1].order, 50);
        assert_eq!(tabs[1].group, DashboardGroup::Personal);
    }
}
