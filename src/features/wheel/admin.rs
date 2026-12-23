//! Ephemeral Components V2 Admin Panel for the Movie Wheel (`/wheel admin` and the
//! `⚙️ Admin` button on active status cards).
//!
//! Replaces `/wheel add`, `/wheel movie`, `/wheel bet`, and `/wheel reset` with a
//! visual, multi-screen panel for managing players, movies (single or bulk edit),
//! round bets, and guided new-season setup.

use std::collections::HashMap;

use anyhow::Context as _;
use chrono::Utc;
use rusqlite::Connection;
use tracing::info;
use twilight_model::channel::message::component::{
    ButtonStyle, Component, Label, SelectMenuType, TextInput, TextInputStyle,
};
use twilight_util::builder::message::SelectMenuBuilder;

use super::actions::{
    Game, active_game, cleanup_resolved_followup, post_season_complete_history, redraw_last,
    remember_status, status_message,
};
use super::ledger::{self, Bet, Rules, STARTING_BALANCE, Season, ledger};
use super::{names, store, ui};
use crate::core::{
    BotCtx, BotEvent, CommandCtx, ComponentInteraction, ModalInteraction, Respond as _, Response,
    Result, user_error,
};
use crate::util::discord::{
    Draft, GuildId, Modal, UserId, VIVY_TEAL, button, buttons, dashboard_back_button, emoji, menu,
    menu_option, menu_row, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::{count, shorten};

const ACCENT: u32 = VIVY_TEAL;
const MAX_ADD_PLAYERS: u8 = 10;
const MAX_MENU_OPTIONS: usize = 25;

/// Short one-line summary for `/dashboard` (only shown to admins/owners in a server).
pub async fn dashboard_summary(ctx: &BotCtx, guild: GuildId) -> Result<String> {
    let g = guild.get();
    let summary = ctx
        .db
        .read(move |conn| {
            let Some(id) = store::active_season(conn, g)? else {
                return Ok("No active season yet".to_string());
            };
            let season = store::load_season(conn, id)?;
            let round = season.rounds.last();
            let round_num = round.map_or(1, |r| r.number);
            let bets = round.map_or(0, |r| r.bets.len());
            Ok(format!(
                "Season {} · Round {round_num} ({}, {})",
                season.number,
                count(season.options.len(), "player"),
                count(bets, "bet"),
            ))
        })
        .await?;
    Ok(summary)
}

/// Renders the Admin Home screen when opened from `/dashboard`.
pub async fn render_home_for_dashboard(ctx: &BotCtx, guild: GuildId) -> Result<Draft> {
    render_home(ctx, guild, None, true).await
}

/// Opens the ephemeral V2 Admin Panel from `/wheel admin`.
pub async fn open_command(ctx: CommandCtx) -> Result<()> {
    require_admin(&ctx.bot, ctx.author_id())?;
    let guild = ctx
        .guild_id()
        .context("guild_only command without a server")?;
    ctx.defer().await?;
    let parent = ctx
        .bot
        .resolve_thread_parent_async(ctx.guild_id(), ctx.channel_id(), ctx.thread_parent_id())
        .await;
    let show_dash =
        ctx.bot
            .allows_with_parent("dashboard", ctx.guild_id(), ctx.channel_id(), parent);
    let draft = render_home(&ctx.bot, guild, None, show_dash).await?;
    ctx.send(draft).await?;
    Ok(())
}

/// Opens the ephemeral V2 Admin Panel from the `⚙️ Admin` button on a public status card.
pub async fn open_from_button(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
) -> Result<()> {
    require_admin(ctx, i.user.id)?;
    i.defer_ephemeral(ctx).await?;
    let parent = ctx
        .resolve_thread_parent_async(Some(guild), i.channel_id, i.thread_parent_id)
        .await;
    let show_dash = ctx.allows_with_parent("dashboard", Some(guild), i.channel_id, parent);
    let draft = render_home(ctx, guild, None, show_dash).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

/// Handles all `wheel:adm:*` button and select menu interactions.
pub async fn on_component(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    action: &str,
) -> Result<()> {
    require_admin(ctx, i.user.id)?;
    let parts: Vec<&str> = action.split(':').collect();
    match parts.as_slice() {
        ["home"] => {
            i.defer(ctx).await?;
            let parent = ctx
                .resolve_thread_parent_async(Some(guild), i.channel_id, i.thread_parent_id)
                .await;
            let show_dash = ctx.allows_with_parent("dashboard", Some(guild), i.channel_id, parent);
            let draft = render_home(ctx, guild, None, show_dash).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["players"] => {
            i.defer(ctx).await?;
            let draft = render_players(ctx, guild, 0, None).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["addplayers"] => {
            handle_add_players(ctx, i, guild).await?;
        }
        ["rmplayer"] => {
            if let Some(page) = parse_menu_page(&i.values) {
                i.defer(ctx).await?;
                let draft = render_players(ctx, guild, page, None).await?;
                i.edit_response(ctx, draft).await?;
            } else {
                handle_remove_player(ctx, i, guild).await?;
            }
        }
        ["movies"] => {
            i.defer(ctx).await?;
            let draft = render_movies(ctx, guild, 0, None).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["movpick"] => {
            if let Some(page) = parse_menu_page(&i.values) {
                i.defer(ctx).await?;
                let draft = render_movies(ctx, guild, page, None).await?;
                i.edit_response(ctx, draft).await?;
            } else {
                handle_movie_pick(ctx, i, guild).await?;
            }
        }
        ["movbulk"] => {
            handle_movie_bulk_open(ctx, i, guild).await?;
        }
        ["bets", round_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            i.defer(ctx).await?;
            let draft = render_bets(ctx, guild, round_num, 0, false, None).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["betsrev", round_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            i.defer(ctx).await?;
            let draft = render_bets(ctx, guild, round_num, 0, true, None).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["betpick", round_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            if let Some(page) = parse_menu_page(&i.values) {
                i.defer(ctx).await?;
                let draft = render_bets(ctx, guild, round_num, page, true, None).await?;
                i.edit_response(ctx, draft).await?;
            } else {
                handle_bet_pick_existing(ctx, i, guild, round_num).await?;
            }
        }
        ["betadd", round_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            let draft = render_bet_add_by(round_num);
            i.create_response(ctx, Response::UpdateMessage(draft))
                .await?;
        }
        ["betby", round_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            let by_id = parse_selected_user_id(&i.values)?;
            i.defer(ctx).await?;
            let draft = render_bet_add_on(ctx, guild, round_num, by_id, 0).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["beton", round_str, by_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            let by_id = parse_nonzero_u64(by_str)?;
            if let Some(page) = parse_menu_page(&i.values) {
                i.defer(ctx).await?;
                let draft = render_bet_add_on(ctx, guild, round_num, by_id, page).await?;
                i.edit_response(ctx, draft).await?;
            } else {
                let on_id = parse_selected_user_id(&i.values)?;
                open_bet_amount_modal(ctx, i, guild, round_num, by_id, on_id).await?;
            }
        }
        ["winpick"] => {
            i.defer(ctx).await?;
            let draft = render_pick_winner(ctx, guild, 0).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["winsel"] => {
            if let Some(page) = parse_menu_page(&i.values) {
                i.defer(ctx).await?;
                let draft = render_pick_winner(ctx, guild, page).await?;
                i.edit_response(ctx, draft).await?;
            } else {
                let uid = parse_selected_user_id(&i.values)?;
                i.defer(ctx).await?;
                let draft = render_pick_winner_confirm(ctx, guild, uid).await?;
                i.edit_response(ctx, draft).await?;
            }
        }
        ["winok", round_str, uid_str] => {
            let round_id: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round ID."))?;
            let uid = parse_nonzero_u64(uid_str)?;
            handle_admin_commit_winner(ctx, i, guild, round_id, uid).await?;
        }
        ["undoask"] => {
            i.defer(ctx).await?;
            let draft = render_undo_winner_confirm(ctx, guild).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["undook", round_str] => {
            let round_id: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round ID."))?;
            handle_admin_undo_winner(ctx, i, guild, round_id).await?;
        }
        ["season"] => {
            i.defer(ctx).await?;
            let draft = render_season_setup(ctx, guild, None).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["newask", keep_str, season_str] => {
            let keep = parse_flag(keep_str)?;
            let season_id: i64 = season_str
                .parse()
                .map_err(|_| user_error("Invalid season ID."))?;
            i.defer(ctx).await?;
            let draft = render_new_season_confirm(ctx, guild, keep, season_id).await?;
            i.edit_response(ctx, draft).await?;
        }
        ["newok", keep_str, season_str] => {
            let keep = parse_flag(keep_str)?;
            let season_id: i64 = season_str
                .parse()
                .map_err(|_| user_error("Invalid season ID."))?;
            handle_new_season_commit(ctx, i, guild, keep, season_id).await?;
        }
        ["poststatus"] => {
            handle_post_status(ctx, i, guild).await?;
        }
        _ => {
            return Err(user_error("That admin panel button is out of date."));
        }
    }
    Ok(())
}

/// Handles all `wheel:adm:*` modal submissions.
pub async fn on_modal(
    ctx: &BotCtx,
    m: &ModalInteraction,
    guild: GuildId,
    action: &str,
) -> Result<()> {
    require_admin(ctx, m.user.id)?;
    let parts: Vec<&str> = action.split(':').collect();
    match parts.as_slice() {
        ["movset", user_str] => {
            let target = parse_nonzero_u64(user_str)?;
            handle_movie_set(ctx, m, guild, target).await?;
        }
        ["movbulkset"] => {
            handle_movie_bulk_submit(ctx, m, guild).await?;
        }
        ["betset", season_str, round_str, by_str, on_str] => {
            let season_id: i64 = season_str
                .parse()
                .map_err(|_| user_error("Invalid season ID."))?;
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            let by_id = parse_nonzero_u64(by_str)?;
            let on_id = parse_nonzero_u64(on_str)?;
            handle_bet_set(ctx, m, guild, Some(season_id), round_num, by_id, on_id).await?;
        }
        ["betset", round_str, by_str, on_str] => {
            let round_num: i64 = round_str
                .parse()
                .map_err(|_| user_error("Invalid round number."))?;
            let by_id = parse_nonzero_u64(by_str)?;
            let on_id = parse_nonzero_u64(on_str)?;
            handle_bet_set(ctx, m, guild, None, round_num, by_id, on_id).await?;
        }
        _ => {
            return Err(user_error("That admin modal is out of date."));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// State helpers
// ---------------------------------------------------------------------------------------

async fn ensure_loaded_season(ctx: &BotCtx, guild: GuildId) -> Result<Season> {
    let g = guild.get();
    let now = Utc::now().timestamp();
    ctx.db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let id = store::ensure_season(&tx, g, now)?;
            let season = store::load_season(&tx, id)?;
            tx.commit()?;
            Ok(season)
        })
        .await
}

fn require_admin(ctx: &BotCtx, user: UserId) -> Result<()> {
    if ctx.is_admin(user) || ctx.is_owner(user) {
        Ok(())
    } else {
        Err(user_error("Only admins can use the wheel admin panel."))
    }
}

fn parse_flag(s: &str) -> Result<bool> {
    match s {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(user_error("Invalid admin action flag.")),
    }
}

fn parse_nonzero_u64(s: &str) -> Result<u64> {
    s.parse::<u64>()
        .ok()
        .filter(|&id| id != 0)
        .ok_or_else(|| user_error("Invalid user ID."))
}

fn parse_selected_user_id(values: &[String]) -> Result<u64> {
    let raw = values
        .first()
        .ok_or_else(|| user_error("Pick a user first."))?;
    parse_nonzero_u64(raw)
}

fn parse_menu_page(values: &[String]) -> Option<usize> {
    values
        .first()?
        .strip_prefix("__page:")?
        .parse::<usize>()
        .ok()
}

/// Paginates an arbitrary list of `(label, value, description)` menu items so no option is
/// ever silently dropped past Discord's 25-option select menu cap.
fn paginate_menu_options(
    items: Vec<(String, String, Option<String>)>,
    page: usize,
    base_placeholder: &str,
) -> (
    Vec<twilight_util::builder::message::SelectMenuOptionBuilder>,
    String,
) {
    let total = items.len();
    if total <= MAX_MENU_OPTIONS {
        let opts = items
            .into_iter()
            .map(|(label, value, desc)| {
                let opt = menu_option(shorten(&label, 100), value);
                match desc {
                    Some(d) => opt.description(shorten(&d, 100)),
                    None => opt,
                }
            })
            .collect();
        return (opts, base_placeholder.to_string());
    }
    const PAGE_SIZE: usize = MAX_MENU_OPTIONS - 2; // 23 items + up to 2 nav options
    let total_pages = total.div_ceil(PAGE_SIZE);
    let page = page.min(total_pages - 1);
    let start = page * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(total);

    let mut opts = Vec::with_capacity(MAX_MENU_OPTIONS);
    if page > 0 {
        opts.push(
            menu_option(
                format!("Earlier options (page {}/{total_pages})", page),
                format!("__page:{}", page - 1),
            )
            .emoji(emoji("⬅️")),
        );
    }
    for (label, value, desc) in &items[start..end] {
        let opt = menu_option(shorten(label, 100), value.clone());
        opts.push(match desc {
            Some(d) => opt.description(shorten(d, 100)),
            None => opt,
        });
    }
    if page + 1 < total_pages {
        opts.push(
            menu_option(
                format!("More options (page {}/{total_pages})", page + 2),
                format!("__page:{}", page + 1),
            )
            .emoji(emoji("➡️"))
            .description(format!("{} more available", total - end)),
        );
    }
    let placeholder = format!("{base_placeholder} ({}–{} of {total})", start + 1, end);
    (opts, placeholder)
}

async fn redraw_suffix(ctx: &BotCtx, guild: GuildId) -> &'static str {
    match redraw_last(ctx, guild).await {
        Some(true) => " (public wheel updated)",
        _ => "",
    }
}

// ---------------------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------------------

async fn render_home(
    ctx: &BotCtx,
    guild: GuildId,
    notice: Option<&str>,
    show_dashboard_back: bool,
) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    let user_ids = ledger::users(&season);
    let names = names::lookup(ctx, guild, &user_ids).await;
    Ok(build_home_draft(
        &season,
        &names,
        notice,
        show_dashboard_back,
    ))
}

fn build_home_draft(
    season: &Season,
    names: &ui::Names,
    notice: Option<&str>,
    show_dashboard_back: bool,
) -> Draft {
    let numbers = ledger(season);
    let current = numbers.last();
    let latest_round = season.rounds.last();
    let round_num = latest_round.map_or(1, |r| r.number);
    let won_set: Vec<u64> = season.rounds.iter().filter_map(|r| r.winner).collect();
    let remaining = season
        .options
        .iter()
        .filter(|uid| !won_set.contains(uid))
        .count();
    let total_opts = season.options.len();
    let rules_label = match season.rules {
        Rules::Pool => "Pool",
        Rules::Classic => "Classic",
    };
    let status_label = if ledger::is_season_over(season) {
        "Season complete"
    } else if total_opts == 0 {
        "Waiting for players"
    } else if remaining <= 1 {
        "Add at least 2 players to start"
    } else {
        "Open for bets"
    };
    let sealed = latest_round.is_some_and(|r| ledger::is_sealed(season.rules, r));

    let mut lines = vec![format!(
        "## ⚙️ Movie Wheel Admin — Season {} · Round {round_num}",
        season.number
    )];
    if let Some(n) = notice {
        lines.push(n.to_string());
    }
    let pot_part = match current {
        Some(led) if season.rules == Rules::Pool && sealed => {
            if led.carried > 0 {
                format!(" · 🔒 Sealed (carried pot: **{}**)", led.carried)
            } else {
                " · 🔒 Sealed".to_string()
            }
        }
        Some(led) if season.rules == Rules::Pool => format!(" · Pot: **{}**", led.pot),
        _ => String::new(),
    };
    lines.push(format!(
        "**Status:** {status_label} · **Rules:** {rules_label}{pot_part}"
    ));

    if season.options.is_empty() {
        lines
            .push("\n**Wheel Options:** *(none yet — tap **Players** to add people!)*".to_string());
    } else {
        lines.push(format!(
            "\n**Wheel Options ({remaining}/{total_opts} left):**"
        ));
        for &uid in season.options.iter().take(15) {
            let name = ui::name(names, uid);
            let movie = season
                .movies
                .get(&uid)
                .map(|m| format!(" — *{m}*"))
                .unwrap_or_else(|| " — *(no movie)*".to_string());
            let mark = if won_set.contains(&uid) {
                "✅ "
            } else {
                "• "
            };
            lines.push(format!("{mark}**{name}**{movie}"));
        }
        if season.options.len() > 15 {
            lines.push(format!("-# …and {} more.", season.options.len() - 15));
        }
    }

    let round_bets = latest_round.map_or(0, |r| r.bets.len());
    if sealed {
        lines.push(format!(
            "\n**Round {round_num} Bets:** {} (sealed)",
            count(round_bets, "bet")
        ));
    } else {
        let round_bet_total: i64 = latest_round
            .map(|r| {
                r.bets
                    .iter()
                    .fold(0i64, |acc, b| acc.saturating_add(b.amount))
            })
            .unwrap_or(0);
        lines.push(format!(
            "\n**Round {round_num} Bets:** {} (total {round_bet_total})",
            count(round_bets, "bet")
        ));
    }

    let undo_ready = ledger::undoable_round(season).is_some();

    let row = buttons([
        button("wheel:adm:players", "Players", ButtonStyle::Primary).emoji(emoji("👥")),
        button("wheel:adm:movies", "Movies", ButtonStyle::Primary)
            .emoji(emoji("🎬"))
            .disabled(season.options.is_empty()),
        button(
            format!("wheel:adm:bets:{round_num}"),
            "Bets",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("💸")),
        button("wheel:adm:season", "New Season", ButtonStyle::Secondary).emoji(emoji("🔄")),
        button("wheel:adm:poststatus", "Post Status", ButtonStyle::Success).emoji(emoji("📣")),
    ]);

    let mut row2 = vec![
        button("wheel:adm:winpick", "Pick Winner", ButtonStyle::Primary)
            .emoji(emoji("✨"))
            .disabled(remaining <= 1 || ledger::is_season_over(season)),
        button("wheel:adm:undoask", "Undo Winner", ButtonStyle::Danger)
            .emoji(emoji("⏪"))
            .disabled(!undo_ready),
        button("wheel:adm:home", "Refresh", ButtonStyle::Secondary).emoji(emoji("🔄")),
    ];
    if show_dashboard_back {
        row2.push(dashboard_back_button());
    }

    let children = vec![
        v2_text(lines.join("\n")),
        v2_separator(),
        row,
        buttons(row2),
    ];

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(ACCENT), children)])
}

async fn render_players(
    ctx: &BotCtx,
    guild: GuildId,
    page: usize,
    notice: Option<&str>,
) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    let names = names::lookup(ctx, guild, &season.options).await;
    Ok(build_players_draft(&season, &names, page, notice))
}

fn build_players_draft(
    season: &Season,
    names: &ui::Names,
    page: usize,
    notice: Option<&str>,
) -> Draft {
    let won_set: Vec<u64> = season.rounds.iter().filter_map(|r| r.winner).collect();
    let mut lines = vec![format!(
        "## 👥 Wheel Players — Season {} ({})",
        season.number,
        count(season.options.len(), "player")
    )];
    if let Some(n) = notice {
        lines.push(n.to_string());
    }
    if season.options.is_empty() {
        lines.push("No players on the wheel yet. Pick members below to add them.".to_string());
    } else {
        for &uid in season.options.iter().take(20) {
            let name = ui::name(names, uid);
            let movie = season
                .movies
                .get(&uid)
                .map(|m| format!(" — *{m}*"))
                .unwrap_or_default();
            let won = if won_set.contains(&uid) { " ✅" } else { "" };
            lines.push(format!("• **{name}**{movie}{won}"));
        }
        if season.options.len() > 20 {
            lines.push(format!("-# …and {} more.", season.options.len() - 20));
        }
    }

    let locked = season.rounds.last().is_some_and(|r| r.winner.is_some());
    if locked {
        lines.push(
            "\n-# Season complete — start a **New Season** (or **Undo Winner** first) to change players."
                .to_string(),
        );
    }

    let add_select = SelectMenuBuilder::new("wheel:adm:addplayers", SelectMenuType::User)
        .placeholder("Add players to the wheel (pick up to 10)…")
        .min_values(1)
        .max_values(MAX_ADD_PLAYERS)
        .disabled(locked);

    let mut children = vec![
        v2_text(lines.join("\n")),
        v2_separator(),
        menu_row(add_select),
    ];

    if !season.options.is_empty() {
        let mut sorted = season.options.clone();
        sorted.sort_by(|a, b| ui::name(names, *a).cmp(ui::name(names, *b)));
        let items: Vec<(String, String, Option<String>)> = sorted
            .into_iter()
            .map(|uid| {
                let label = ui::name(names, uid).to_string();
                let won = won_set.contains(&uid);
                let desc = match (won, season.movies.get(&uid)) {
                    (true, Some(movie)) => Some(format!("Already won · {movie}")),
                    (true, None) => Some("Already won a round this season".to_string()),
                    (false, Some(movie)) => Some(movie.clone()),
                    (false, None) => None,
                };
                (label, uid.to_string(), desc)
            })
            .collect();
        let (rm_options, placeholder) =
            paginate_menu_options(items, page, "Remove a player from the wheel…");
        let rm_menu = menu("wheel:adm:rmplayer", rm_options)
            .placeholder(placeholder)
            .disabled(locked);
        children.push(menu_row(rm_menu));
    }

    let nav = buttons([
        button("wheel:adm:home", "Admin Home", ButtonStyle::Secondary).emoji(emoji("⬅️")),
        button("wheel:adm:movies", "Set Movies", ButtonStyle::Primary)
            .emoji(emoji("🎬"))
            .disabled(season.options.is_empty()),
        button("wheel:adm:poststatus", "Post Status", ButtonStyle::Success).emoji(emoji("📣")),
    ]);
    children.push(nav);

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(ACCENT), children)])
}

async fn render_movies(
    ctx: &BotCtx,
    guild: GuildId,
    page: usize,
    notice: Option<&str>,
) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    let names = names::lookup(ctx, guild, &season.options).await;
    Ok(build_movies_draft(&season, &names, page, notice))
}

fn build_movies_draft(
    season: &Season,
    names: &ui::Names,
    page: usize,
    notice: Option<&str>,
) -> Draft {
    let mut lines = vec![format!("## 🎬 Wheel Movies — Season {}", season.number)];
    if let Some(n) = notice {
        lines.push(n.to_string());
    }
    if season.options.is_empty() {
        lines.push("No players on the wheel yet. Add players first!".to_string());
    } else {
        for &uid in season.options.iter().take(20) {
            let name = ui::name(names, uid);
            let movie = season
                .movies
                .get(&uid)
                .map(|m| format!("*{m}*"))
                .unwrap_or_else(|| "*(not set)*".to_string());
            lines.push(format!("• **{name}** — {movie}"));
        }
        if season.options.len() > 20 {
            lines.push(format!("-# …and {} more.", season.options.len() - 20));
        }
        lines.push(
            "\n-# Pick one player below to set/clear their movie, or use **Bulk Edit** to set everyone at once."
                .to_string(),
        );
    }

    let mut children = vec![v2_text(lines.join("\n")), v2_separator()];

    if !season.options.is_empty() {
        let mut sorted = season.options.clone();
        sorted.sort_by(|a, b| ui::name(names, *a).cmp(ui::name(names, *b)));
        let items: Vec<(String, String, Option<String>)> = sorted
            .into_iter()
            .map(|uid| {
                let label = ui::name(names, uid).to_string();
                let desc = Some(
                    season
                        .movies
                        .get(&uid)
                        .cloned()
                        .unwrap_or_else(|| "(no movie set)".to_string()),
                );
                (label, uid.to_string(), desc)
            })
            .collect();
        let (opts, placeholder) =
            paginate_menu_options(items, page, "Pick a player to edit or clear their movie…");
        let select = menu("wheel:adm:movpick", opts).placeholder(placeholder);
        children.push(menu_row(select));
    }

    let nav = buttons([
        button("wheel:adm:home", "Admin Home", ButtonStyle::Secondary).emoji(emoji("⬅️")),
        button(
            "wheel:adm:movbulk",
            "Bulk Edit Movies",
            ButtonStyle::Primary,
        )
        .emoji(emoji("📝"))
        .disabled(season.options.is_empty()),
        button("wheel:adm:players", "Players", ButtonStyle::Secondary).emoji(emoji("👥")),
        button("wheel:adm:poststatus", "Post Status", ButtonStyle::Success).emoji(emoji("📣")),
    ]);
    children.push(nav);

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(ACCENT), children)])
}

async fn render_bets(
    ctx: &BotCtx,
    guild: GuildId,
    requested_round: i64,
    page: usize,
    revealed: bool,
    notice: Option<&str>,
) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    let user_ids = ledger::users(&season);
    let names = names::lookup(ctx, guild, &user_ids).await;
    Ok(build_bets_draft(
        &season,
        &names,
        requested_round,
        page,
        revealed,
        notice,
    ))
}

fn build_bets_draft(
    season: &Season,
    names: &ui::Names,
    requested_round: i64,
    page: usize,
    revealed: bool,
    notice: Option<&str>,
) -> Draft {
    let total_rounds = season.rounds.len();
    if total_rounds == 0 {
        return build_home_draft(
            season,
            names,
            notice.or(Some("No rounds found yet.")),
            false,
        );
    }
    let idx = if requested_round <= 0 {
        total_rounds - 1
    } else {
        season
            .rounds
            .iter()
            .position(|r| r.number == requested_round)
            .unwrap_or(total_rounds - 1)
    };
    let round = &season.rounds[idx];
    let round_num = round.number;
    let sealed = ledger::is_sealed(season.rules, round);
    let sealed_hidden = sealed && !revealed;

    let numbers = ledger(season);
    let round_ledger = numbers.get(idx);

    let mut lines = vec![format!(
        "## 💸 Round {round_num} Bets — Season {}",
        season.number
    )];
    if let Some(n) = notice {
        lines.push(n.to_string());
    }
    if sealed && !sealed_hidden {
        lines.push(
            "-# 🔒 This round is sealed — bets below are hidden from players until a winner is picked."
                .to_string(),
        );
    }
    if let Some(winner) = round.winner {
        lines.push(format!("**Winner:** 🏆 {}", ui::name(names, winner)));
    }
    if let Some(led) = round_ledger
        && !led.standings.is_empty()
    {
        let balances: Vec<String> = led
            .standings
            .iter()
            .take(10)
            .map(|s| format!("{}: `{}`", ui::name(names, s.user), s.money))
            .collect();
        lines.push(format!("-# Balances: {}", balances.join(" · ")));
    }
    if round.bets.is_empty() {
        lines.push("No bets in this round yet.".to_string());
    } else if sealed_hidden {
        lines.push(format!(
            "🔒 **{} sealed** in Round {round_num}.\n\
             -# Hidden by default so playing admins don't accidentally see sealed picks. Use **◀ Prev** for past rounds, **Add / Set Bet** to set a bet, or tap **Reveal Sealed Bets** below to inspect/edit.",
            count(round.bets.len(), "bet"),
        ));
    } else {
        for b in round.bets.iter().take(20) {
            lines.push(format!(
                "• **{}** → **{}**: `{}`",
                ui::name(names, b.by),
                ui::name(names, b.on),
                b.amount
            ));
        }
        if round.bets.len() > 20 {
            lines.push(format!("-# …and {} more.", round.bets.len() - 20));
        }
    }

    let mut children = vec![v2_text(lines.join("\n")), v2_separator()];

    if !round.bets.is_empty() {
        if sealed_hidden {
            children.push(buttons([button(
                format!("wheel:adm:betsrev:{round_num}"),
                "Reveal Sealed Bets",
                ButtonStyle::Danger,
            )
            .emoji(emoji("👁️"))]));
        } else {
            let items: Vec<(String, String, Option<String>)> = round
                .bets
                .iter()
                .map(|b| {
                    let label = format!("{} → {}", ui::name(names, b.by), ui::name(names, b.on));
                    (
                        label,
                        format!("{}:{}", b.by, b.on),
                        Some(format!("Current bet: {} (enter 0 to remove)", b.amount)),
                    )
                })
                .collect();
            let (bet_opts, placeholder) =
                paginate_menu_options(items, page, "Edit or remove an existing bet…");
            let select =
                menu(format!("wheel:adm:betpick:{round_num}"), bet_opts).placeholder(placeholder);
            children.push(menu_row(select));
        }
    }

    let prev_id = if idx > 0 {
        format!("wheel:adm:bets:{}", season.rounds[idx - 1].number)
    } else {
        "wheel:adm:noop:prev".to_string()
    };
    let next_id = if idx + 1 < total_rounds {
        format!("wheel:adm:bets:{}", season.rounds[idx + 1].number)
    } else {
        "wheel:adm:noop:next".to_string()
    };

    let nav = buttons([
        button("wheel:adm:home", "Admin Home", ButtonStyle::Secondary).emoji(emoji("⬅️")),
        button(prev_id, "◀ Prev", ButtonStyle::Secondary).disabled(idx == 0),
        button(
            "wheel:adm:noop:page",
            format!("Round {round_num}/{total_rounds}"),
            ButtonStyle::Secondary,
        )
        .disabled(true),
        button(next_id, "Next ▶", ButtonStyle::Secondary).disabled(idx + 1 >= total_rounds),
        button(
            format!("wheel:adm:betadd:{round_num}"),
            "Add / Set Bet",
            ButtonStyle::Primary,
        )
        .emoji(emoji("➕"))
        .disabled(season.options.is_empty()),
    ]);
    children.push(nav);

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(ACCENT), children)])
}

fn render_bet_add_by(round_num: i64) -> Draft {
    let picker =
        SelectMenuBuilder::new(format!("wheel:adm:betby:{round_num}"), SelectMenuType::User)
            .placeholder("Step 1/2: Who made the bet?")
            .min_values(1)
            .max_values(1);
    let back = buttons([button(
        format!("wheel:adm:bets:{round_num}"),
        format!("Back to Round {round_num}"),
        ButtonStyle::Secondary,
    )
    .emoji(emoji("⬅️"))]);
    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT),
            vec![
                v2_text(format!(
                    "## ➕ Add / Set Bet — Round {round_num}\nSelect the member who placed the bet."
                )),
                v2_separator(),
                menu_row(picker),
                back,
            ],
        )])
}

async fn render_bet_add_on(
    ctx: &BotCtx,
    guild: GuildId,
    round_num: i64,
    by_id: u64,
    page: usize,
) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    if season.options.is_empty() {
        return Err(user_error(
            "No players are on the wheel yet. Add players first.",
        ));
    }
    let mut ids = season.options.clone();
    ids.push(by_id);
    let names = names::lookup(ctx, guild, &ids).await;
    let by_name = ui::name(&names, by_id);

    let mut sorted = season.options.clone();
    sorted.sort_by(|a, b| ui::name(&names, *a).cmp(ui::name(&names, *b)));
    let items: Vec<(String, String, Option<String>)> = sorted
        .into_iter()
        .map(|uid| {
            (
                ui::name(&names, uid).to_string(),
                uid.to_string(),
                season.movies.get(&uid).cloned(),
            )
        })
        .collect();
    let (opts, placeholder) = paginate_menu_options(
        items,
        page,
        &format!("Step 2/2: Who is {by_name} betting on?"),
    );
    let select =
        menu(format!("wheel:adm:beton:{round_num}:{by_id}"), opts).placeholder(placeholder);
    let back = buttons([button(
        format!("wheel:adm:bets:{round_num}"),
        format!("Back to Round {round_num}"),
        ButtonStyle::Secondary,
    )
    .emoji(emoji("⬅️"))]);

    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT),
            vec![
                v2_text(format!(
                    "## ➕ Add / Set Bet — Round {round_num}\nBettor: **{by_name}**\nNow pick which wheel option they bet on."
                )),
                v2_separator(),
                menu_row(select),
                back,
            ],
        )]))
}

async fn render_pick_winner(ctx: &BotCtx, guild: GuildId, page: usize) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    if ledger::is_season_over(&season) {
        return Err(user_error("This season is already complete."));
    }
    let numbers = ledger(&season);
    let current = numbers.last().context("a season has rounds")?;
    if current.options_left.is_empty() {
        return Err(user_error("No options are left on the wheel to pick."));
    }
    if current.options_left.len() <= 1 {
        return Err(user_error(
            "Need at least 2 options on the wheel before picking a winner.",
        ));
    }
    let round_num = season.rounds.last().map_or(1, |r| r.number);
    let names = names::lookup(ctx, guild, &current.options_left).await;
    let mut sorted = current.options_left.clone();
    sorted.sort_by(|a, b| ui::name(&names, *a).cmp(ui::name(&names, *b)));
    let items: Vec<(String, String, Option<String>)> = sorted
        .into_iter()
        .map(|uid| {
            (
                ui::name(&names, uid).to_string(),
                uid.to_string(),
                season.movies.get(&uid).cloned(),
            )
        })
        .collect();
    let (opts, placeholder) =
        paginate_menu_options(items, page, &format!("Pick winner for Round {round_num}…"));
    let select = menu("wheel:adm:winsel", opts).placeholder(placeholder);
    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT),
            vec![
                v2_text(format!(
                    "## ✨ Pick Winner — Season {} · Round {round_num}\nSelect who won the wheel spin.",
                    season.number
                )),
                v2_separator(),
                menu_row(select),
                buttons([
                    button("wheel:adm:home", "Admin Home", ButtonStyle::Secondary)
                        .emoji(emoji("⬅️")),
                ]),
            ],
        )]))
}

async fn render_pick_winner_confirm(ctx: &BotCtx, guild: GuildId, uid: u64) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    if ledger::is_season_over(&season) {
        return Err(user_error("This season is already complete."));
    }
    let numbers = ledger(&season);
    let current = numbers.last().context("a season has rounds")?;
    if current.options_left.len() <= 1 {
        return Err(user_error(
            "Need at least 2 options on the wheel before picking a winner.",
        ));
    }
    if !current.options_left.contains(&uid) {
        return Err(user_error("That option is no longer left on the wheel."));
    }
    let latest = season.rounds.last().context("a season has rounds")?;
    let ends_season = current.options_left.len() <= 2;
    let detail = if ends_season {
        "This settles bets, updates balances, logs the watched movie, and ends the season (only 1 option will remain)."
    } else {
        "This settles bets, updates balances, and logs the watched movie."
    };
    let names = names::lookup(ctx, guild, &[uid]).await;
    let label = ui::with_movie(
        ui::name(&names, uid),
        season.movies.get(&uid).map(String::as_str),
    );
    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT),
            vec![
                v2_text(format!(
                    "## ✨ Confirm Winner — Round {}\nSet **{label}** as the winner of Round {}?\n-# {detail}",
                    latest.number, latest.number
                )),
                v2_separator(),
                buttons([
                    button(
                        format!("wheel:adm:winok:{}:{uid}", latest.id),
                        "Confirm Winner",
                        ButtonStyle::Success,
                    )
                    .emoji(emoji("✅")),
                    button("wheel:adm:winpick", "Back", ButtonStyle::Secondary)
                        .emoji(emoji("⬅️")),
                ]),
            ],
        )]))
}

fn admin_commit_winner_in_tx(
    conn: &mut Connection,
    guild: u64,
    round_id: i64,
    uid: u64,
    now: i64,
) -> Result<(Season, i64, Option<String>)> {
    let tx = conn.transaction()?;
    let game = active_game(&tx, guild)?;
    if ledger::is_season_over(&game.season) {
        return Err(user_error("This season is already complete."));
    }
    let latest = game.season.rounds.last().context("a season has rounds")?;
    if latest.id != round_id || latest.winner.is_some() {
        return Err(user_error("That round is no longer open."));
    }
    let numbers = ledger(&game.season);
    let current = numbers.last().context("a season has rounds")?;
    if current.options_left.len() <= 1 {
        return Err(user_error(
            "Need at least 2 options on the wheel before picking a winner.",
        ));
    }
    if !current.options_left.contains(&uid) {
        return Err(user_error("That option isn't on the wheel any more."));
    }
    let rnum = latest.number;
    let movie = game.season.movies.get(&uid).cloned();
    let remaining_after = current.options_left.iter().filter(|&&o| o != uid).count();
    if remaining_after > 1 {
        store::set_winner(&tx, round_id, uid, now)?;
    } else {
        store::resolve_round(&tx, round_id, uid, now)?;
    }
    let season = store::load_season(&tx, game.season.id)?;
    tx.commit()?;
    Ok((season, rnum, movie))
}

async fn handle_admin_commit_winner(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round_id: i64,
    uid: u64,
) -> Result<()> {
    i.defer(ctx).await?;
    let g = guild.get();
    let now = Utc::now().timestamp();
    let (season, round_num, movie) = ctx
        .db
        .call(move |conn| admin_commit_winner_in_tx(conn, g, round_id, uid, now))
        .await?;
    let names = names::lookup(ctx, guild, &[uid]).await;
    let winner_name = ui::name(&names, uid).to_string();
    ctx.publish(BotEvent::WheelRoundResolved {
        guild_id: guild,
        season: season.number,
        round: round_num,
        winner: UserId::new(uid),
        winner_name: winner_name.clone(),
        movie: movie.clone(),
    });
    let suffix = redraw_suffix(ctx, guild).await;
    let season_over = ledger::is_season_over(&season);
    if season_over && let Some(resolved_idx) = season.rounds.iter().position(|r| r.id == round_id) {
        post_season_complete_history(ctx, i.channel_id, guild, &season, resolved_idx, round_id)
            .await;
    }
    let label = ui::with_movie(&winner_name, movie.as_deref());
    let done_tag = if season_over {
        " — season complete!"
    } else {
        ""
    };
    let note = format!("✅ Set **{label}** as winner of Round {round_num}{done_tag}{suffix}.");
    let parent = ctx
        .resolve_thread_parent_async(Some(guild), i.channel_id, i.thread_parent_id)
        .await;
    let show_dash = ctx.allows_with_parent("dashboard", Some(guild), i.channel_id, parent);
    let draft = render_home(ctx, guild, Some(&note), show_dash).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn render_undo_winner_confirm(ctx: &BotCtx, guild: GuildId) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    let Some(prev_idx) = ledger::undoable_round(&season) else {
        return Err(user_error(
            "Only the latest winner can be undone, and only while nobody has bet in the new round.",
        ));
    };
    let prev = &season.rounds[prev_idx];
    let winner_id = prev.winner.unwrap_or(0);
    let names = names::lookup(ctx, guild, &[winner_id]).await;
    let label = ui::with_movie(
        ui::name(&names, winner_id),
        season.movies.get(&winner_id).map(String::as_str),
    );
    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(0xED4245),
            vec![
                v2_text(format!(
                    "## ⏪ Undo Round {} Winner?\nThis reopens **Round {}** (currently won by **{label}**) and retracts its entry from server memory.",
                    prev.number, prev.number
                )),
                v2_separator(),
                buttons([
                    button(
                        format!("wheel:adm:undook:{}", prev.id),
                        "Confirm Undo",
                        ButtonStyle::Danger,
                    )
                    .emoji(emoji("⏪")),
                    button("wheel:adm:home", "Cancel", ButtonStyle::Secondary),
                ]),
            ],
        )]))
}

fn admin_undo_winner_in_tx(conn: &mut Connection, guild: u64, round_id: i64) -> Result<(i64, i64)> {
    let tx = conn.transaction()?;
    let game = active_game(&tx, guild)?;
    let idx = game
        .season
        .rounds
        .iter()
        .position(|r| r.id == round_id)
        .ok_or_else(|| user_error("That round is no longer in the active season."))?;
    if !ledger::can_undo(&game.season, idx) {
        return Err(user_error(
            "Only the latest winner can be undone, and only while nobody has bet in the new round.",
        ));
    }
    let rnum = game.season.rounds[idx].number;
    let snum = game.season.number;
    store::undo_winner(&tx, round_id)?;
    tx.commit()?;
    Ok((snum, rnum))
}

async fn handle_admin_undo_winner(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round_id: i64,
) -> Result<()> {
    i.defer(ctx).await?;
    let g = guild.get();
    let (season_num, round_num) = ctx
        .db
        .call(move |conn| admin_undo_winner_in_tx(conn, g, round_id))
        .await?;
    ctx.publish(BotEvent::WheelRoundUndone {
        guild_id: guild,
        season: season_num,
        round: round_num,
    });
    cleanup_resolved_followup(ctx, round_id, round_num, None).await;
    let suffix = redraw_suffix(ctx, guild).await;
    let note = format!("⏪ Undid winner of Round {round_num}{suffix}.");
    let parent = ctx
        .resolve_thread_parent_async(Some(guild), i.channel_id, i.thread_parent_id)
        .await;
    let show_dash = ctx.allows_with_parent("dashboard", Some(guild), i.channel_id, parent);
    let draft = render_home(ctx, guild, Some(&note), show_dash).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn render_season_setup(ctx: &BotCtx, guild: GuildId, notice: Option<&str>) -> Result<Draft> {
    let season = ensure_loaded_season(ctx, guild).await?;
    Ok(build_season_setup_draft(&season, notice))
}

fn build_season_setup_draft(season: &Season, notice: Option<&str>) -> Draft {
    let won_set: Vec<u64> = season.rounds.iter().filter_map(|r| r.winner).collect();
    let unwatched_movies = season
        .movies
        .keys()
        .filter(|uid| !won_set.contains(uid))
        .count();
    let resolved_rounds = season.rounds.iter().filter(|r| r.winner.is_some()).count();

    let mut lines = vec![format!(
        "## 🔄 New Season Setup — Currently Season {}",
        season.number
    )];
    if let Some(n) = notice {
        lines.push(n.to_string());
    }
    lines.push(format!(
        "• **Rounds resolved:** {resolved_rounds}\n\
         • **Current players on wheel:** {}\n\
         • **Unwatched movies that would carry over:** {unwatched_movies}\n\n\
         Starting a new season archives **Season {}** (still viewable with `/wheel status season:{}`) and opens **Season {}** at Round 1 with sealed pool betting ({STARTING_BALANCE} starting balance, 1 pick per round).",
        season.options.len(),
        season.number,
        season.number,
        season.number + 1,
    ));

    let row = buttons([
        button(
            format!("wheel:adm:newask:1:{}", season.id),
            "Keep Players & Unwatched Movies",
            ButtonStyle::Primary,
        )
        .emoji(emoji("♻️"))
        .disabled(season.options.is_empty()),
        button(
            format!("wheel:adm:newask:0:{}", season.id),
            "Start Fresh (Empty Wheel)",
            ButtonStyle::Danger,
        )
        .emoji(emoji("✨")),
        button("wheel:adm:home", "Admin Home", ButtonStyle::Secondary).emoji(emoji("⬅️")),
    ]);

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(ACCENT),
            vec![v2_text(lines.join("\n")), v2_separator(), row],
        )])
}

async fn render_new_season_confirm(
    ctx: &BotCtx,
    guild: GuildId,
    keep_options: bool,
    season_id: i64,
) -> Result<Draft> {
    let g = guild.get();
    let season = ctx
        .db
        .read(move |conn| {
            let active = store::active_season(conn, g)?;
            if active != Some(season_id) {
                return Err(user_error(
                    "The active season changed since this panel was opened. Refresh and try again.",
                ));
            }
            Ok(store::load_season(conn, season_id)?)
        })
        .await?;

    let detail = if keep_options {
        format!(
            "End **Season {}** and start **Season {}** keeping all **{}** (carrying over unwatched movies, clearing watched winners)?",
            season.number,
            season.number + 1,
            count(season.options.len(), "player"),
        )
    } else {
        format!(
            "End **Season {}** and start a brand-new empty **Season {}**?",
            season.number,
            season.number + 1,
        )
    };

    let row = buttons([
        button(
            format!("wheel:adm:newok:{}:{season_id}", u8::from(keep_options)),
            format!("Confirm Start Season {}", season.number + 1),
            ButtonStyle::Danger,
        )
        .emoji(emoji("✅")),
        button("wheel:adm:season", "Cancel", ButtonStyle::Secondary),
    ]);

    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(0xED4245),
            vec![
                v2_text(format!(
                    "## ⚠️ Confirm New Season\n{detail}\n\n-# Season {} stays archived and viewable with `/wheel status season:{}` and `/wheel history season:{}`.",
                    season.number, season.number, season.number
                )),
                v2_separator(),
                row,
            ],
        )]))
}

// ---------------------------------------------------------------------------------------
// Mutations & modals
// ---------------------------------------------------------------------------------------

fn admin_add_players_in_tx(
    conn: &mut Connection,
    guild: u64,
    now: i64,
    ids: &[u64],
) -> Result<usize> {
    let tx = conn.transaction()?;
    let season_id = store::ensure_season(&tx, guild, now)?;
    let loaded = store::load_season(&tx, season_id)?;
    if loaded.rounds.last().is_some_and(|r| r.winner.is_some()) {
        return Err(user_error(
            "This season is already complete. Start a New Season (or Undo Winner first) to change players.",
        ));
    }
    let mut added = 0usize;
    for &uid in ids {
        if store::add_option(&tx, season_id, uid)? {
            added += 1;
        }
    }
    tx.commit()?;
    Ok(added)
}

async fn handle_add_players(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId) -> Result<()> {
    let mut ids = Vec::new();
    for raw in &i.values {
        let id = parse_nonzero_u64(raw)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err(user_error("Pick at least one member to add."));
    }
    i.defer(ctx).await?;
    let g = guild.get();
    let now = Utc::now().timestamp();
    let list = ids.clone();
    let added_count = ctx
        .db
        .call(move |conn| admin_add_players_in_tx(conn, g, now, &list))
        .await?;
    let note = if added_count > 0 {
        info!(
            guild = g,
            added = added_count,
            "wheel players added via admin panel"
        );
        let suffix = redraw_suffix(ctx, guild).await;
        format!(
            "✅ Added {} to the wheel{suffix}.",
            count(added_count, "player")
        )
    } else {
        "ℹ️ Everyone you picked is already on the wheel.".to_string()
    };
    let draft = render_players(ctx, guild, 0, Some(&note)).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

fn admin_remove_player_in_tx(
    conn: &mut Connection,
    guild: u64,
    now: i64,
    uid: u64,
) -> Result<bool> {
    let tx = conn.transaction()?;
    let season_id = store::ensure_season(&tx, guild, now)?;
    let loaded = store::load_season(&tx, season_id)?;
    if loaded.rounds.last().is_some_and(|r| r.winner.is_some()) {
        return Err(user_error(
            "This season is already complete. Start a New Season (or Undo Winner first) to change players.",
        ));
    }
    let ok = store::remove_option(&tx, season_id, uid)?;
    tx.commit()?;
    Ok(ok)
}

async fn handle_remove_player(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
) -> Result<()> {
    let uid = parse_selected_user_id(&i.values)?;
    i.defer(ctx).await?;
    let g = guild.get();
    let now = Utc::now().timestamp();
    let removed = ctx
        .db
        .call(move |conn| admin_remove_player_in_tx(conn, g, now, uid))
        .await?;
    let names = names::lookup(ctx, guild, &[uid]).await;
    let name = ui::name(&names, uid);
    let note = if removed {
        info!(
            guild = g,
            user = uid,
            "wheel player removed via admin panel"
        );
        let suffix = redraw_suffix(ctx, guild).await;
        format!("🗑️ Removed **{name}** from the wheel{suffix}.")
    } else {
        format!("ℹ️ **{name}** wasn't on the wheel.")
    };
    let draft = render_players(ctx, guild, 0, Some(&note)).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn handle_movie_pick(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId) -> Result<()> {
    let uid = parse_selected_user_id(&i.values)?;
    let season = ensure_loaded_season(ctx, guild).await?;
    let names = names::lookup(ctx, guild, &[uid]).await;
    let name = ui::name(&names, uid);
    let current = season.movies.get(&uid).map(String::as_str);

    let mut modal = Modal::new(
        format!("wheel:adm:movset:{uid}"),
        shorten(&format!("Movie for {name}"), 45),
    );
    #[allow(deprecated, reason = "label goes on the wrapping Label")]
    let input = TextInput {
        id: None,
        custom_id: "movie".to_string(),
        label: None,
        max_length: Some(ui::MAX_MOVIE as u16),
        min_length: None,
        placeholder: Some("Movie title (leave blank to clear)".to_string()),
        required: Some(false),
        style: TextInputStyle::Short,
        value: current.map(str::to_string),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Movie title".to_string(),
        description: Some("Leave empty to clear this player's movie.".to_string()),
        component: Box::new(Component::TextInput(input)),
    }));
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

async fn handle_movie_set(
    ctx: &BotCtx,
    m: &ModalInteraction,
    guild: GuildId,
    uid: u64,
) -> Result<()> {
    let raw = m.first_value().unwrap_or_default();
    let movie = ui::clean_movie(raw).map_err(user_error)?;
    m.defer(ctx).await?;
    let g = guild.get();
    let now = Utc::now().timestamp();
    let saved = movie.clone();
    let on_wheel = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let season = store::ensure_season(&tx, g, now)?;
            let ok = store::set_movie(&tx, season, uid, saved.as_deref())?;
            tx.commit()?;
            Ok(ok)
        })
        .await?;
    let names = names::lookup(ctx, guild, &[uid]).await;
    let name = ui::name(&names, uid);
    let note = match (on_wheel, movie) {
        (false, _) => format!("⚠️ **{name}** is no longer on the wheel."),
        (true, Some(title)) => {
            info!(guild = g, user = uid, "wheel movie set via admin panel");
            let suffix = redraw_suffix(ctx, guild).await;
            format!("✅ Set **{name}**'s movie to *{title}*{suffix}.")
        }
        (true, None) => {
            info!(guild = g, user = uid, "wheel movie cleared via admin panel");
            let suffix = redraw_suffix(ctx, guild).await;
            format!("✅ Cleared **{name}**'s movie{suffix}.")
        }
    };
    let draft = render_movies(ctx, guild, 0, Some(&note)).await?;
    m.edit_response(ctx, draft).await?;
    Ok(())
}

async fn handle_movie_bulk_open(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
) -> Result<()> {
    let season = ensure_loaded_season(ctx, guild).await?;
    if season.options.is_empty() {
        return Err(user_error(
            "Add players to the wheel before editing movies.",
        ));
    }
    let names = names::lookup(ctx, guild, &season.options).await;
    let prefill = format_bulk_movies(&season, &names);

    let mut modal = Modal::new("wheel:adm:movbulkset", "Bulk Edit Wheel Movies");
    #[allow(deprecated, reason = "label goes on the wrapping Label")]
    let input = TextInput {
        id: None,
        custom_id: "movies".to_string(),
        label: None,
        max_length: Some(4000),
        min_length: None,
        placeholder: Some("Name: Movie Title (one per line)".to_string()),
        required: Some(false),
        style: TextInputStyle::Paragraph,
        value: Some(shorten(&prefill, 4000)),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "One player per line (Name: Movie)".to_string(),
        description: Some("Leave after ':' blank to clear a movie.".to_string()),
        component: Box::new(Component::TextInput(input)),
    }));
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

async fn handle_movie_bulk_submit(
    ctx: &BotCtx,
    m: &ModalInteraction,
    guild: GuildId,
) -> Result<()> {
    let raw = m.first_value().unwrap_or_default().to_string();
    m.defer(ctx).await?;
    let season = ensure_loaded_season(ctx, guild).await?;
    let names = names::lookup(ctx, guild, &season.options).await;
    let parsed = parse_bulk_movies(&raw, &season.options, &names)?;

    let g = guild.get();
    let now = Utc::now().timestamp();
    let updates = parsed.updates;
    let changed = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let season_id = store::ensure_season(&tx, g, now)?;
            let mut count = 0usize;
            for (uid, movie) in updates {
                if store::set_movie(&tx, season_id, uid, movie.as_deref())? {
                    count += 1;
                }
            }
            tx.commit()?;
            Ok(count)
        })
        .await?;

    let suffix = if changed > 0 {
        info!(guild = g, updated = changed, "wheel movies bulk-updated");
        redraw_suffix(ctx, guild).await
    } else {
        ""
    };
    let mut note = format!("✅ Updated {}{suffix}.", count(changed, "movie entry"));
    if !parsed.unmatched.is_empty() {
        let shown: Vec<&str> = parsed
            .unmatched
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        let extra = parsed.unmatched.len().saturating_sub(5);
        let tail = if extra > 0 {
            format!(" (+{extra} more)")
        } else {
            String::new()
        };
        note.push_str(&format!(
            "\n⚠️ Unmatched lines ignored: {}{tail}",
            shown.join(", ")
        ));
    }
    let draft = render_movies(ctx, guild, 0, Some(&note)).await?;
    m.edit_response(ctx, draft).await?;
    Ok(())
}

fn format_bulk_movies(season: &Season, names: &ui::Names) -> String {
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for &uid in &season.options {
        *name_counts
            .entry(ui::name(names, uid).to_lowercase())
            .or_insert(0) += 1;
    }
    season
        .options
        .iter()
        .map(|&uid| {
            let raw_name = ui::name(names, uid);
            let ambiguous = name_counts
                .get(&raw_name.to_lowercase())
                .copied()
                .unwrap_or(0)
                > 1
                || raw_name.contains(':')
                || raw_name.contains('|');
            let key = if ambiguous {
                format!("{raw_name} [#{uid}]")
            } else {
                raw_name.to_string()
            };
            match season.movies.get(&uid) {
                Some(movie) => format!("{key}: {movie}"),
                None => format!("{key}: "),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct BulkMoviesParsed {
    updates: Vec<(u64, Option<String>)>,
    unmatched: Vec<String>,
}

/// Splits a bulk movie line into `(player_key, movie_text)`.
/// Only treats `[#<uid>]:` as a player disambiguation suffix when `uid` is an active option
/// on the wheel and the text before `[#` matches that player's display name (so a movie title
/// like `Alice: Episode [#123]: Finale` still splits at `Alice:`).
fn split_bulk_line<'a>(
    trimmed: &'a str,
    options: &[u64],
    names: &ui::Names,
) -> Option<(Option<u64>, &'a str, &'a str)> {
    if let Some(tag_start) = trimmed.find("[#")
        && let Some(rel_end) = trimmed[tag_start + 2..].find(']')
    {
        let id_end = tag_start + 2 + rel_end;
        if let Ok(uid) = trimmed[tag_start + 2..id_end].parse::<u64>()
            && options.contains(&uid)
        {
            let lhs = trimmed[..tag_start].trim();
            let after = trimmed[id_end + 1..].trim_start();
            if lhs.eq_ignore_ascii_case(ui::name(names, uid))
                && let Some(rhs) = after.strip_prefix(':').or_else(|| after.strip_prefix('|'))
            {
                return Some((Some(uid), lhs, rhs));
            }
        }
    }
    let (lhs, rhs) = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('|'))?;
    Some((None, lhs.trim(), rhs))
}

fn parse_bulk_movies(raw: &str, options: &[u64], names: &ui::Names) -> Result<BulkMoviesParsed> {
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    let mut by_name: HashMap<String, u64> = HashMap::new();
    for &uid in options {
        let lower = ui::name(names, uid).to_lowercase();
        *name_counts.entry(lower.clone()).or_insert(0) += 1;
        by_name.insert(lower, uid);
    }
    let mut updates = Vec::new();
    let mut unmatched = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((tagged_uid, lhs, rhs)) = split_bulk_line(trimmed, options, names) else {
            unmatched.push(shorten(trimmed, 30));
            continue;
        };
        let uid = tagged_uid.filter(|id| options.contains(id)).or_else(|| {
            let key = lhs.to_lowercase();
            if name_counts.get(&key).copied().unwrap_or(0) == 1 {
                by_name.get(&key).copied()
            } else {
                lhs.parse::<u64>().ok().filter(|id| options.contains(id))
            }
        });
        let Some(uid) = uid else {
            unmatched.push(shorten(lhs, 30));
            continue;
        };
        let movie = ui::clean_movie(rhs).map_err(user_error)?;
        if let Some(existing) = updates.iter_mut().find(|(id, _)| *id == uid) {
            existing.1 = movie;
        } else {
            updates.push((uid, movie));
        }
    }
    Ok(BulkMoviesParsed { updates, unmatched })
}

async fn handle_bet_pick_existing(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round_num: i64,
) -> Result<()> {
    let raw = i
        .values
        .first()
        .ok_or_else(|| user_error("Pick a bet first."))?;
    let Some((by_str, on_str)) = raw.split_once(':') else {
        return Err(user_error("Invalid bet selection."));
    };
    let by_id = parse_nonzero_u64(by_str)?;
    let on_id = parse_nonzero_u64(on_str)?;
    open_bet_amount_modal(ctx, i, guild, round_num, by_id, on_id).await
}

async fn open_bet_amount_modal(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    round_num: i64,
    by_id: u64,
    on_id: u64,
) -> Result<()> {
    let season = ensure_loaded_season(ctx, guild).await?;
    let current_amount = season
        .rounds
        .iter()
        .find(|r| r.number == round_num)
        .and_then(|r| r.bets.iter().find(|b| b.by == by_id && b.on == on_id))
        .map(|b| b.amount);
    let names = names::lookup(ctx, guild, &[by_id, on_id]).await;
    let title = shorten(
        &format!(
            "R{round_num}: {} → {}",
            ui::name(&names, by_id),
            ui::name(&names, on_id)
        ),
        45,
    );

    let mut modal = Modal::new(
        format!("wheel:adm:betset:{}:{round_num}:{by_id}:{on_id}", season.id),
        title,
    );
    #[allow(deprecated, reason = "label goes on the wrapping Label")]
    let input = TextInput {
        id: None,
        custom_id: "amount".to_string(),
        label: None,
        max_length: Some(12),
        min_length: Some(1),
        placeholder: Some("0 to remove, or positive whole number".to_string()),
        required: Some(true),
        style: TextInputStyle::Short,
        value: current_amount.map(|a| a.to_string()),
    };
    modal.components.push(Component::Label(Label {
        id: None,
        label: "Bet amount (0 removes the bet)".to_string(),
        description: Some("Whole number from 0 to 1,000,000,000.".to_string()),
        component: Box::new(Component::TextInput(input)),
    }));
    i.create_response(ctx, Response::Modal(modal)).await?;
    Ok(())
}

async fn handle_bet_set(
    ctx: &BotCtx,
    m: &ModalInteraction,
    guild: GuildId,
    expected_season: Option<i64>,
    round_num: i64,
    by_id: u64,
    on_id: u64,
) -> Result<()> {
    let raw = m.first_value().unwrap_or_default().trim();
    let amount: i64 = raw
        .replace([',', '_', ' '], "")
        .parse()
        .map_err(|_| user_error("Enter a whole number from 0 to 1,000,000,000."))?;
    if !(0..=1_000_000_000).contains(&amount) {
        return Err(user_error("The amount must be from 0 to 1,000,000,000."));
    }
    m.defer(ctx).await?;
    let g = guild.get();
    let bet = Bet {
        by: by_id,
        on: on_id,
        amount,
    };
    let saved = bet.clone();
    let changed = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let game = active_game(&tx, g)?;
            if let Some(expected) = expected_season
                && game.season.id != expected
            {
                return Err(user_error(
                    "A new season started while that bet form was open. Reopen Bets in `/wheel admin`.",
                ));
            }
            let found = game
                .season
                .rounds
                .iter()
                .find(|r| r.number == round_num)
                .ok_or_else(|| {
                    user_error(format!(
                        "Pick a round from 1 to {}.",
                        game.season.rounds.len()
                    ))
                })?;
            let ok = if saved.amount == 0 {
                store::remove_bet(&tx, found.id, saved.by, saved.on)?
            } else {
                store::place_bet(&tx, found.id, &saved)?;
                true
            };
            tx.commit()?;
            Ok(ok)
        })
        .await?;

    let names = names::lookup(ctx, guild, &[by_id, on_id]).await;
    let by_name = ui::name(&names, by_id);
    let on_name = ui::name(&names, on_id);
    let suffix = if changed {
        redraw_suffix(ctx, guild).await
    } else {
        ""
    };
    let note = match (amount, changed) {
        (0, true) => {
            info!(
                guild = g,
                round = round_num,
                by = by_id,
                on = on_id,
                "wheel bet removed via admin panel"
            );
            format!("🗑 Removed **{by_name}** → **{on_name}** in Round {round_num}{suffix}.")
        }
        (0, false) => format!("ℹ️ **{by_name}** had no bet on **{on_name}** in Round {round_num}."),
        _ => {
            info!(
                guild = g,
                round = round_num,
                by = by_id,
                on = on_id,
                amount,
                "wheel bet set via admin panel"
            );
            format!(
                "✅ Set **{by_name}** → **{on_name}** to `{amount}` in Round {round_num}{suffix}."
            )
        }
    };
    let draft = render_bets(ctx, guild, round_num, 0, false, Some(&note)).await?;
    m.edit_response(ctx, draft).await?;
    Ok(())
}

fn new_season_commit_in_tx(
    conn: &mut Connection,
    guild: u64,
    keep_options: bool,
    season_id: i64,
    now: i64,
) -> Result<(usize, usize, usize)> {
    let tx = conn.transaction()?;
    let active = store::active_season(&tx, guild)?;
    if active != Some(season_id) {
        return Err(user_error(
            "The season changed since this confirmation was opened. Try again.",
        ));
    }
    let mut options = Vec::new();
    let mut movies = Vec::new();
    if let Some(old) = active {
        if keep_options {
            let old_season = store::load_season(&tx, old)?;
            let won: Vec<u64> = old_season.rounds.iter().filter_map(|r| r.winner).collect();
            movies = old_season
                .movies
                .into_iter()
                .filter(|(uid, _)| !won.contains(uid))
                .collect();
            options = old_season.options;
        }
        store::end_season(&tx, old, now)?;
    }
    let new_id = store::start_season(&tx, guild, &options, now)?;
    for (uid, movie) in &movies {
        store::set_movie(&tx, new_id, *uid, Some(movie))?;
    }
    tx.execute(
        "DELETE FROM wheel_status_messages WHERE guild_id = ?1",
        [guild],
    )?;
    let number = store::seasons(&tx, guild)?.len();
    tx.commit()?;
    Ok((number, options.len(), movies.len()))
}

async fn handle_new_season_commit(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    guild: GuildId,
    keep_options: bool,
    season_id: i64,
) -> Result<()> {
    i.defer(ctx).await?;
    let g = guild.get();
    let now = Utc::now().timestamp();
    let (new_number, kept_players, kept_movies) = ctx
        .db
        .call(move |conn| new_season_commit_in_tx(conn, g, keep_options, season_id, now))
        .await?;

    info!(
        guild = g,
        season = new_number,
        keep_options,
        "started new wheel season via admin panel"
    );

    let note = if keep_options {
        format!(
            "🎉 **Season {new_number} started!** Carried over {} and {} unwatched movie(s). Use **Movies** to update picks or **Post Status** to publish Round 1.",
            count(kept_players, "player"),
            kept_movies,
        )
    } else {
        format!(
            "🎉 **Season {new_number} started!** Tap **Players** to add members, **Movies** to set everyone's pick in one shot, and **Post Status** when ready."
        )
    };
    let show_dash =
        ctx.allows_with_parent("dashboard", Some(guild), i.channel_id, i.thread_parent_id);
    let draft = render_home(ctx, guild, Some(&note), show_dash).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn handle_post_status(ctx: &BotCtx, i: &ComponentInteraction, guild: GuildId) -> Result<()> {
    i.defer(ctx).await?;
    let season = ensure_loaded_season(ctx, guild).await?;
    let Some(index) = season.rounds.len().checked_sub(1) else {
        return Err(user_error("No rounds exist for this season yet."));
    };
    let round_num = season.rounds[index].number;
    let season_num = season.number;
    let game = Game {
        season,
        active: true,
    };
    let status = status_message(ctx, guild, &game, index).await?;
    let (name, png) = status.picture;
    let sent = Draft::new()
        .file(name, png)
        .components(status.buttons)
        .send(&ctx.http, i.channel_id)
        .await?;
    remember_status(ctx, guild, sent.channel_id, sent.id).await;
    let show_dash =
        ctx.allows_with_parent("dashboard", Some(guild), i.channel_id, i.thread_parent_id);
    let note = format!("📣 Posted **Season {season_num} · Round {round_num}** in this channel.");
    let draft = render_home(ctx, guild, Some(&note), show_dash).await?;
    i.edit_response(ctx, draft).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::wheel::ledger::Round;

    fn sample_season() -> Season {
        Season {
            id: 10,
            number: 2,
            rules: Rules::Pool,
            options: vec![1, 2, 3],
            movies: HashMap::from([(1, "Alien".into()), (2, "Spirited Away".into())]),
            rounds: vec![Round {
                id: 100,
                number: 1,
                winner: None,
                claims: vec![1],
                bets: vec![Bet {
                    by: 1,
                    on: 2,
                    amount: 500,
                }],
            }],
        }
    }

    #[test]
    fn bulk_movies_round_trips_and_handles_clear_and_unmatched() {
        let season = sample_season();
        let names = HashMap::from([
            (1, "Alice".into()),
            (2, "Bob".into()),
            (3, "Charlie".into()),
        ]);
        let text = format_bulk_movies(&season, &names);
        assert_eq!(text, "Alice: Alien\nBob: Spirited Away\nCharlie: ");

        let edited = "alice: Aliens\nBob: \nCharlie | Dune\nGhost: Nope\n";
        let parsed = parse_bulk_movies(edited, &season.options, &names).unwrap();
        assert_eq!(
            parsed.updates,
            vec![
                (1, Some("Aliens".to_string())),
                (2, None),
                (3, Some("Dune".to_string())),
            ]
        );
        assert_eq!(parsed.unmatched, vec!["Ghost"]);
    }

    #[test]
    fn bulk_movies_disambiguates_duplicate_and_colon_names() {
        let season = Season {
            id: 10,
            number: 2,
            rules: Rules::Pool,
            options: vec![1, 2, 3],
            movies: HashMap::from([(1, "Alien".into()), (2, "Jaws".into()), (3, "Dune".into())]),
            rounds: vec![Round {
                id: 100,
                number: 1,
                winner: None,
                claims: Vec::new(),
                bets: Vec::new(),
            }],
        };
        let names = HashMap::from([
            (1, "Alex".into()),
            (2, "Alex".into()),
            (3, "Dr: Who".into()),
        ]);
        let formatted = format_bulk_movies(&season, &names);
        assert_eq!(
            formatted,
            "Alex [#1]: Alien\nAlex [#2]: Jaws\nDr: Who [#3]: Dune"
        );
        let parsed = parse_bulk_movies(&formatted, &season.options, &names).unwrap();
        assert!(parsed.unmatched.is_empty());
        assert_eq!(
            parsed.updates,
            vec![
                (1, Some("Alien".to_string())),
                (2, Some("Jaws".to_string())),
                (3, Some("Dune".to_string())),
            ]
        );
    }

    fn collect_custom_ids(val: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(id) = val.get("custom_id").and_then(|v| v.as_str()) {
            out.push(id.to_string());
        }
        if let Some(arr) = val.get("components").and_then(|v| v.as_array()) {
            for child in arr {
                collect_custom_ids(child, out);
            }
        }
        if let Some(arr) = val.as_array() {
            for child in arr {
                collect_custom_ids(child, out);
            }
        }
    }

    #[test]
    fn admin_v2_screens_render_valid_v2_containers_with_unique_custom_ids() {
        use std::collections::HashSet;
        use twilight_model::channel::message::MessageFlags;

        let season = sample_season();
        let names = HashMap::from([
            (1, "Alice".into()),
            (2, "Bob".into()),
            (3, "Charlie".into()),
        ]);
        for draft in [
            build_home_draft(&season, &names, None, true),
            build_home_draft(&season, &names, None, false),
            build_players_draft(&season, &names, 0, None),
            build_movies_draft(&season, &names, 0, None),
            build_bets_draft(&season, &names, 1, 0, false, None),
            build_bets_draft(&season, &names, 1, 0, true, None),
            build_season_setup_draft(&season, None),
            render_bet_add_by(1),
        ] {
            assert!(
                draft
                    .flags
                    .is_some_and(|f| f.contains(MessageFlags::IS_COMPONENTS_V2))
            );
            assert!(
                draft
                    .flags
                    .is_some_and(|f| f.contains(MessageFlags::EPHEMERAL))
            );
            let j = serde_json::to_value(draft.components.unwrap()).unwrap();
            let mut ids = Vec::new();
            collect_custom_ids(&j, &mut ids);
            let unique: HashSet<&String> = ids.iter().collect();
            assert_eq!(
                ids.len(),
                unique.len(),
                "duplicate custom_id found in admin screen: {ids:?}"
            );
            for id in &ids {
                assert!(id.len() <= 100, "custom_id too long: {id}");
            }
        }
    }

    #[test]
    fn admin_home_hides_sealed_pot_and_totals_and_supports_completed_season_undo() {
        let mut season = sample_season();
        season.rounds[0].bets = vec![Bet {
            by: 1,
            on: 2,
            amount: 173,
        }];
        let names = HashMap::from([
            (1, "Alice".into()),
            (2, "Bob".into()),
            (3, "Charlie".into()),
        ]);
        let home =
            serde_json::to_string(&build_home_draft(&season, &names, None, false).components)
                .unwrap();
        assert!(home.contains("Sealed"), "{home}");
        assert!(home.contains("1 bet (sealed)"), "{home}");
        assert!(!home.contains("173"), "admin home leaked bet total: {home}");
        assert!(
            !home.contains("Pot: **173**"),
            "admin home leaked live pot: {home}"
        );

        // Completed 2-option season after 1 winner (1 option left, no Round 2):
        // Pick Winner disabled, Undo Winner enabled.
        let complete = Season {
            id: 11,
            number: 3,
            rules: Rules::Pool,
            options: vec![1, 2],
            movies: HashMap::new(),
            rounds: vec![Round {
                id: 200,
                number: 1,
                winner: Some(1),
                claims: vec![1, 2],
                bets: vec![Bet {
                    by: 1,
                    on: 1,
                    amount: 100,
                }],
            }],
        };
        let done_json =
            serde_json::to_value(build_home_draft(&complete, &names, None, false).components)
                .unwrap();
        let done_text = serde_json::to_string(&done_json).unwrap();
        assert!(done_text.contains("Season complete"), "{done_text}");
        assert!(done_text.contains("(1/2 left)"), "{done_text}");
        // Find Pick Winner (disabled) and Undo Winner (enabled).
        fn find_button<'a>(
            val: &'a serde_json::Value,
            custom_id: &str,
        ) -> Option<&'a serde_json::Value> {
            if val.get("custom_id").and_then(|v| v.as_str()) == Some(custom_id) {
                return Some(val);
            }
            if let Some(arr) = val.get("components").and_then(|v| v.as_array()) {
                for child in arr {
                    if let Some(found) = find_button(child, custom_id) {
                        return Some(found);
                    }
                }
            }
            if let Some(arr) = val.as_array() {
                for child in arr {
                    if let Some(found) = find_button(child, custom_id) {
                        return Some(found);
                    }
                }
            }
            None
        }
        assert!(
            find_button(&done_json, "wheel:adm:winpick")
                .unwrap()
                .get("disabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        );
        assert!(
            !find_button(&done_json, "wheel:adm:undoask")
                .unwrap()
                .get("disabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        );

        // Players screen on a completed season disables Add / Remove select menus.
        let players_done =
            serde_json::to_value(build_players_draft(&complete, &names, 0, None).components)
                .unwrap();
        assert!(
            find_button(&players_done, "wheel:adm:addplayers")
                .unwrap()
                .get("disabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        );
        assert!(
            find_button(&players_done, "wheel:adm:rmplayer")
                .unwrap()
                .get("disabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        );
    }

    #[test]
    fn admin_bets_gates_sealed_round_behind_explicit_reveal_button() {
        let mut season = sample_season();
        season.rounds[0].bets = vec![Bet {
            by: 1,
            on: 2,
            amount: 173,
        }];
        let names = HashMap::from([
            (1, "Alice".into()),
            (2, "Bob".into()),
            (3, "Charlie".into()),
        ]);

        // Unrevealed open sealed Pool round: hides Alice -> Bob and 173, shows Reveal button.
        let hidden =
            serde_json::to_string(&build_bets_draft(&season, &names, 1, 0, false, None).components)
                .unwrap();
        assert!(hidden.contains("wheel:adm:betsrev:1"), "{hidden}");
        assert!(hidden.contains("Reveal Sealed Bets"), "{hidden}");
        assert!(hidden.contains("1 bet sealed"), "{hidden}");
        assert!(
            !hidden.contains("173"),
            "unrevealed bets leaked amount: {hidden}"
        );
        assert!(
            !hidden.contains("Alice → Bob") && !hidden.contains("**Alice** → **Bob**"),
            "unrevealed bets leaked pick: {hidden}"
        );
        assert!(
            !hidden.contains("wheel:adm:betpick:1"),
            "unrevealed bets must not render edit dropdown with picks: {hidden}"
        );

        // Explicitly revealed open sealed Pool round: shows bets and edit dropdown.
        let shown =
            serde_json::to_string(&build_bets_draft(&season, &names, 1, 0, true, None).components)
                .unwrap();
        assert!(shown.contains("173"), "{shown}");
        assert!(shown.contains("wheel:adm:betpick:1"), "{shown}");
        assert!(!shown.contains("wheel:adm:betsrev:1"), "{shown}");

        // Resolved Pool round and Classic open round always show bets immediately (revealed=false).
        let mut resolved = season.clone();
        resolved.rounds[0].winner = Some(2);
        let resolved_json = serde_json::to_string(
            &build_bets_draft(&resolved, &names, 1, 0, false, None).components,
        )
        .unwrap();
        assert!(resolved_json.contains("173"), "{resolved_json}");
        assert!(
            !resolved_json.contains("wheel:adm:betsrev:1"),
            "{resolved_json}"
        );

        let mut classic = season;
        classic.rules = Rules::Classic;
        let classic_json = serde_json::to_string(
            &build_bets_draft(&classic, &names, 1, 0, false, None).components,
        )
        .unwrap();
        assert!(classic_json.contains("173"), "{classic_json}");
        assert!(
            !classic_json.contains("wheel:adm:betsrev:1"),
            "{classic_json}"
        );
    }

    #[test]
    fn admin_tx_flows_commit_finale_lock_players_undo_and_start_new_season() {
        use crate::core::db::test_connection;

        const GUILD: u64 = 77;
        const ALICE: u64 = 1;
        const BOB: u64 = 2;
        const CHARLIE: u64 = 3;

        let mut conn = test_connection("wheel", store::MIGRATIONS);
        assert_eq!(
            admin_add_players_in_tx(&mut conn, GUILD, 100, &[ALICE, BOB]).unwrap(),
            2
        );
        let s1_id = store::active_season(&conn, GUILD).unwrap().unwrap();
        store::set_movie(&conn, s1_id, ALICE, Some("Alien")).unwrap();
        store::set_movie(&conn, s1_id, BOB, Some("Heat")).unwrap();
        let r1_id = store::load_season(&conn, s1_id).unwrap().rounds[0].id;

        // Resolving 2-option Round 1 ends the season without opening Round 2.
        let (done, rnum, movie) =
            admin_commit_winner_in_tx(&mut conn, GUILD, r1_id, ALICE, 200).unwrap();
        assert_eq!(rnum, 1);
        assert_eq!(movie.as_deref(), Some("Alien"));
        assert_eq!(done.rounds.len(), 1);
        assert!(ledger::is_season_over(&done));

        // Adding or removing players on a completed season is refused.
        assert!(admin_add_players_in_tx(&mut conn, GUILD, 210, &[CHARLIE]).is_err());
        assert!(admin_remove_player_in_tx(&mut conn, GUILD, 210, BOB).is_err());

        // Admin Undo Winner reopens Round 1 and unblocks player edits.
        let (snum, undone_round) = admin_undo_winner_in_tx(&mut conn, GUILD, r1_id).unwrap();
        assert_eq!((snum, undone_round), (1, 1));
        assert_eq!(
            admin_add_players_in_tx(&mut conn, GUILD, 220, &[CHARLIE]).unwrap(),
            1
        );
        assert!(admin_remove_player_in_tx(&mut conn, GUILD, 230, CHARLIE).unwrap());

        // Resolve Round 1 again to finish Season 1, then start Season 2 keeping players & unwatched movie.
        admin_commit_winner_in_tx(&mut conn, GUILD, r1_id, ALICE, 240).unwrap();
        let (new_num, kept_players, kept_movies) =
            new_season_commit_in_tx(&mut conn, GUILD, true, s1_id, 300).unwrap();
        assert_eq!((new_num, kept_players, kept_movies), (2, 2, 1));
        let s2_id = store::active_season(&conn, GUILD).unwrap().unwrap();
        let s2 = store::load_season(&conn, s2_id).unwrap();
        assert_eq!(s2.rules, Rules::Pool);
        assert_eq!(s2.options, vec![ALICE, BOB]);
        assert_eq!(s2.movies.get(&ALICE), None); // watched movie cleared
        assert_eq!(s2.movies.get(&BOB).map(String::as_str), Some("Heat")); // unwatched movie kept
    }
}
