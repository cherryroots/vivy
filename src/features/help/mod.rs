//! `/help`: interactive Components V2 directory of Vivy's command categories.
//!
//! Lists every command category enabled in the current server/channel, with a select menu
//! to drill into any category and inspect its slash commands, subcommands, options,
//! right-click App commands, and chat shortcuts.

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::application::command::{
    Command as CommandDefinition, CommandOption, CommandOptionType, CommandType,
};
use twilight_model::application::interaction::InteractionContextType;
use twilight_model::channel::message::component::ButtonStyle;

use crate::core::interaction::{Choice, Typed, choice};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, DashboardCtx, DashboardGroup,
    DashboardSummary, DashboardTab, Feature, Respond as _, Response, Result,
};
use crate::util::count;
use crate::util::discord::{
    ChannelId, Draft, GuildId, UserId, VIVY_TEAL, button, buttons, dashboard_back_button, emoji,
    menu, menu_option, menu_row, no_pings, v2_container, v2_separator, v2_text,
};

const OVERVIEW_KEY: &str = "overview";
const CHAT_TOOLS_KEY: &str = "chat_tools";
const MAX_TEXT_CHARS: usize = 3900;
const MAX_QUICK_JUMP_BUTTONS: usize = 4;

pub struct Help;

fn help_tab() -> DashboardTab {
    DashboardTab {
        key: "help",
        emoji: "❓",
        label: "Help",
        order: 55,
        group: DashboardGroup::Personal,
    }
}

#[async_trait]
impl Feature for Help {
    fn name(&self) -> &'static str {
        "help"
    }

    fn commands(&self) -> Vec<Command> {
        vec![
            Command::slash::<HelpCommand>(|ctx| Box::pin(run(ctx)))
                .autocomplete(|ctx, typed| Box::pin(autocomplete(ctx, typed))),
        ]
    }

    fn dashboard_tabs(&self, _ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        vec![help_tab()]
    }

    async fn dashboard_summaries(
        &self,
        _ctx: &BotCtx,
        _req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        Ok(vec![DashboardSummary {
            tab: help_tab(),
            detail: "Browse commands, apps, and chat tools".to_string(),
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "help" {
            return Ok(None);
        }
        let parent = ctx
            .resolve_thread_parent_async(req.guild, req.channel, req.thread_parent)
            .await;
        let categories = build_categories(ctx, req.guild, req.channel, parent, req.user);
        Ok(Some(render_card(
            &ctx.bot_name,
            &categories,
            OVERVIEW_KEY,
            true,
        )))
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        let (in_dashboard, action) = match action.strip_prefix("d:") {
            Some(rest) => (true, rest),
            None => (false, action),
        };
        let selected = if action == "cat" {
            interaction
                .values
                .first()
                .map(|v| v.as_str())
                .unwrap_or(OVERVIEW_KEY)
        } else if action == "home" {
            OVERVIEW_KEY
        } else if let Some(key) = action.strip_prefix("jump:") {
            key
        } else {
            return Err(crate::core::user_error("That help button is out of date."));
        };

        let parent = ctx
            .resolve_thread_parent_async(
                interaction.guild_id,
                interaction.channel_id,
                interaction.thread_parent_id,
            )
            .await;
        let categories = build_categories(
            ctx,
            interaction.guild_id,
            interaction.channel_id,
            parent,
            interaction.user.id,
        );
        let card = render_card(&ctx.bot_name, &categories, selected, in_dashboard);
        interaction
            .create_response(ctx, Response::UpdateMessage(card))
            .await?;
        Ok(())
    }
}

/// `/help`: browse command categories and see what each command does.
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "help",
    desc = "Browse Vivy's command categories and see all commands"
)]
pub struct HelpCommand {
    /// Jump straight to a category
    #[command(autocomplete = true)]
    category: Option<String>,
}

async fn autocomplete(ctx: CommandCtx, typed: Typed) -> Result<Vec<Choice>> {
    let parent = ctx
        .bot
        .resolve_thread_parent_async(ctx.guild_id(), ctx.channel_id(), ctx.thread_parent_id())
        .await;
    let categories = build_categories(
        &ctx.bot,
        ctx.guild_id(),
        ctx.channel_id(),
        parent,
        ctx.author_id(),
    );
    Ok(category_choices(&categories, &typed.value))
}

fn category_choices(categories: &[Category], query: &str) -> Vec<Choice> {
    let needle = query.trim().to_lowercase();
    categories
        .iter()
        .filter(|cat| {
            needle.is_empty()
                || cat.key.to_lowercase().contains(&needle)
                || cat.title.to_lowercase().contains(&needle)
                || cat.summary.to_lowercase().contains(&needle)
        })
        .take(25)
        .map(|cat| {
            let label = crate::util::shorten(&format!("{} {}", cat.emoji, cat.title), 100);
            choice(label, cat.key.clone())
        })
        .collect()
}

fn resolve_category_selection<'a>(categories: &'a [Category], requested: Option<&str>) -> &'a str {
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return OVERVIEW_KEY;
    };
    let lower = raw.to_lowercase();
    if let Some(cat) = categories.iter().find(|c| c.key.eq_ignore_ascii_case(raw)) {
        return &cat.key;
    }
    if let Some(cat) = categories
        .iter()
        .find(|c| c.title.to_lowercase().contains(&lower) || c.key.to_lowercase().contains(&lower))
    {
        return &cat.key;
    }
    OVERVIEW_KEY
}

async fn run(ctx: CommandCtx) -> Result<()> {
    let HelpCommand { category } = ctx.parse()?;
    let parent = ctx
        .bot
        .resolve_thread_parent_async(ctx.guild_id(), ctx.channel_id(), ctx.thread_parent_id())
        .await;
    let categories = build_categories(
        &ctx.bot,
        ctx.guild_id(),
        ctx.channel_id(),
        parent,
        ctx.author_id(),
    );
    let selected = resolve_category_selection(&categories, category.as_deref());
    let card = render_card(&ctx.bot.bot_name, &categories, selected, false);
    ctx.ephemeral().send(card).await?;
    Ok(())
}

/// One help category shown in the overview list and select menu.
#[derive(Debug, Clone)]
struct Category {
    key: String,
    emoji: &'static str,
    title: String,
    summary: &'static str,
    entries: Vec<CommandEntry>,
    tip: Option<&'static str>,
}

/// One command or capability line inside a category.
#[derive(Debug, Clone)]
struct CommandEntry {
    syntax: String,
    description: String,
    is_app: bool,
    is_admin: bool,
    /// For chat-tool entries: the backing feature name (e.g. `"drawing"`), used to tailor
    /// overview `@Vivy` example prompts to features that are actually enabled.
    tool_feature: Option<&'static str>,
}

struct CategoryMeta {
    key: &'static str,
    emoji: &'static str,
    title: &'static str,
    summary: &'static str,
    tip: Option<&'static str>,
    admin_tip: Option<&'static str>,
}

/// Display order and friendly metadata for known feature categories.
const KNOWN_CATEGORIES: &[CategoryMeta] = &[
    CategoryMeta {
        key: "dashboard",
        emoji: "🎛️",
        title: "Dashboard",
        summary: "Manage reminders, routines, pages, memory, cards, music, timezone, and help",
        tip: Some(
            "Run `/dashboard` to see live counts across everything, or `/dashboard section:` to jump straight in.",
        ),
        admin_tip: Some(
            "Run `/dashboard` for your personal tools plus server-wide Routines, Memory, Pages, Cards, Wheel Admin, Snails Backfill, Workspace (and Owner Bot Status) panels.",
        ),
    },
    CategoryMeta {
        key: "chat",
        emoji: "💬",
        title: "Chat & AI",
        summary: "Explain, translate, and chat with @Vivy",
        tip: Some(
            "Mention `@Vivy` anywhere to chat, reply to her messages to continue, or react with ❌ to delete / 🔁 to retry.",
        ),
        admin_tip: None,
    },
    CategoryMeta {
        key: "games",
        emoji: "🎮",
        title: "Games",
        summary: "Connect 4, 3D Jenga, Hunger Games, Who Said It?, and leaderboards",
        tip: Some("Use `/games leaderboard` to check server rankings or switch tabs."),
        admin_tip: Some(
            "Use `/games leaderboard` to check server rankings — admins can reset any leaderboard directly from the card.",
        ),
    },
    CategoryMeta {
        key: "media_studio",
        emoji: "🎬",
        title: "Media Studio",
        summary: "Right-click any video, audio, or image for instant GIF, caption, trim, or transcribe",
        tip: Some(
            "Right-click a message → **Apps → Media Studio** for instant sandboxed quick edits, or ask `@Vivy` in chat for custom edits/charts via the sandbox.",
        ),
        admin_tip: None,
    },
    CategoryMeta {
        key: "physics",
        emoji: "🎲",
        title: "Physics & Dice",
        summary: "3D physics dice tray and MuJoCo simulations",
        tip: Some(
            "You can also ask `@Vivy` to roll dice or simulate custom 3D physics scenes in chat.",
        ),
        admin_tip: None,
    },
    CategoryMeta {
        key: "reminders",
        emoji: "🌍",
        title: "Timezone & Reminders",
        summary: "Set your local timezone (manage reminders inside /dashboard)",
        tip: Some(
            "Quick shortcut: say `@Vivy remind me in 20 minutes to check the oven`, or open `/dashboard`.",
        ),
        admin_tip: None,
    },
    CategoryMeta {
        key: "wheel",
        emoji: "🎡",
        title: "Movie Wheel",
        summary: "Movie night wheel, betting rounds, and balance history",
        tip: Some("Click Claim, Bet, or Change Name right on the wheel status card."),
        admin_tip: Some(
            "Admins can open `/wheel admin` (or click ⚙️ Admin on the wheel card / Dashboard) to manage players, movies, bets, and new seasons.",
        ),
    },
    CategoryMeta {
        key: "snails",
        emoji: "🐌",
        title: "Snails (Reposts)",
        summary: "Repost detection leaderboard, recent catches, and checks",
        tip: Some("Right-click any message → **Apps → Check Snail** to check if it's a repost."),
        admin_tip: Some(
            "Right-click any message → **Apps → Check Snail**, reset via `/snails`, or manage history backfill in `/dashboard`.",
        ),
    },
    CategoryMeta {
        key: "ai_detect",
        emoji: "🔎",
        title: "AI Detection",
        summary: "Inspect images for C2PA/AI metadata, Sightengine pixel scores, and SynthID",
        tip: Some(
            "Right-click any message with images → **Apps → Detect AI** for a private breakdown with an optional Share button.",
        ),
        admin_tip: None,
    },
];

fn message_app_description(name: &str) -> &'static str {
    match name {
        "Explain this" => "Explain a message, link, or image with context",
        "Translate this" => "Translate a message into your Discord language",
        "Check Snail" => "Check whether a message's link or image was already posted here",
        "Media Studio" => {
            "Quick-edit a message's video, audio, or image (Make GIF, Meme Caption, Trim/Speed, Mute, Rotate, Collage, or Transcribe)"
        }
        "Detect AI" => "Check a message's images for AI metadata/C2PA, pixel scores, and SynthID",
        _ => "Right-click message App command",
    }
}

/// Whether `syntax` (a slash command or subcommand signature) requires bot admin status.
fn is_admin_command(syntax: &str) -> bool {
    let base = syntax.split(['<', '[']).next().unwrap_or(syntax).trim();
    matches!(base, "/wheel admin")
}

fn allows_in_context(def: &CommandDefinition, in_guild: bool) -> bool {
    if in_guild {
        return true;
    }
    match &def.contexts {
        Some(contexts) => contexts.contains(&InteractionContextType::BotDm),
        None => true,
    }
}

/// Expands a Discord command definition into one or more readable entries (flattening subcommands).
fn entries_from_definition(def: &CommandDefinition) -> Vec<CommandEntry> {
    if def.kind == CommandType::Message {
        return vec![CommandEntry {
            syntax: format!("Apps → {}", def.name),
            description: message_app_description(&def.name).to_string(),
            is_app: true,
            is_admin: false,
            tool_feature: None,
        }];
    }

    let mut out = Vec::new();
    let has_subcommands = def.options.iter().any(|opt| {
        matches!(
            opt.kind,
            CommandOptionType::SubCommand | CommandOptionType::SubCommandGroup
        )
    });

    if !has_subcommands {
        let syntax = format_command_syntax(&format!("/{}", def.name), &def.options);
        out.push(CommandEntry {
            is_admin: is_admin_command(&syntax),
            syntax,
            description: def.description.clone(),
            is_app: false,
            tool_feature: None,
        });
        return out;
    }

    for opt in &def.options {
        match opt.kind {
            CommandOptionType::SubCommand => {
                let base = format!("/{} {}", def.name, opt.name);
                let sub_opts = opt.options.as_deref().unwrap_or(&[]);
                let syntax = format_command_syntax(&base, sub_opts);
                out.push(CommandEntry {
                    is_admin: is_admin_command(&syntax),
                    syntax,
                    description: opt.description.clone(),
                    is_app: false,
                    tool_feature: None,
                });
            }
            CommandOptionType::SubCommandGroup => {
                if let Some(children) = &opt.options {
                    for sub in children {
                        let base = format!("/{} {} {}", def.name, opt.name, sub.name);
                        let sub_opts = sub.options.as_deref().unwrap_or(&[]);
                        let syntax = format_command_syntax(&base, sub_opts);
                        out.push(CommandEntry {
                            is_admin: is_admin_command(&syntax),
                            syntax,
                            description: sub.description.clone(),
                            is_app: false,
                            tool_feature: None,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn format_command_syntax(base: &str, options: &[CommandOption]) -> String {
    let mut s = base.to_string();
    for opt in options {
        if matches!(
            opt.kind,
            CommandOptionType::SubCommand | CommandOptionType::SubCommandGroup
        ) {
            continue;
        }
        if opt.required.unwrap_or(false) {
            s.push_str(&format!(" <{}>", opt.name));
        } else {
            s.push_str(&format!(" [{}]", opt.name));
        }
    }
    s
}

/// Builds the ordered list of help categories available in this server/channel.
fn build_categories(
    bot: &BotCtx,
    guild: Option<GuildId>,
    channel: ChannelId,
    thread_parent: Option<ChannelId>,
    caller: UserId,
) -> Vec<Category> {
    let in_guild = guild.is_some();
    let is_admin = bot.is_admin(caller) || bot.is_owner(caller);
    let mut by_feature: HashMap<&'static str, Vec<CommandEntry>> = HashMap::new();

    for fc in bot.commands.iter() {
        if fc.feature == "help" {
            continue;
        }
        if !bot.allows_with_parent(fc.feature, guild, channel, thread_parent) {
            continue;
        }
        if !allows_in_context(&fc.command.definition, in_guild) {
            continue;
        }
        let entries: Vec<CommandEntry> = entries_from_definition(&fc.command.definition)
            .into_iter()
            .filter(|e| is_admin || !e.is_admin)
            .collect();
        if !entries.is_empty() {
            by_feature.entry(fc.feature).or_default().extend(entries);
        }
    }

    let mut categories = Vec::new();

    // Put "✨ Ask Vivy (Chat Tools)" first when chat is enabled here.
    if bot.allows_with_parent("chat", guild, channel, thread_parent) {
        let tool_entries = enabled_chat_tool_entries(bot, guild, channel, thread_parent, caller);
        if !tool_entries.is_empty() {
            categories.push(Category {
                key: CHAT_TOOLS_KEY.to_string(),
                emoji: "✨",
                title: "Ask Vivy (Chat Tools)".to_string(),
                summary: "Things you can ask @Vivy to do directly in chat",
                entries: tool_entries,
                tip: Some(
                    "Just mention `@Vivy` in plain English — she picks the right tool automatically.",
                ),
            });
        }
    }

    for meta in KNOWN_CATEGORIES {
        if let Some(entries) = by_feature.remove(meta.key)
            && !entries.is_empty()
        {
            let tip = if is_admin {
                meta.admin_tip.or(meta.tip)
            } else {
                meta.tip
            };
            categories.push(Category {
                key: meta.key.to_string(),
                emoji: meta.emoji,
                title: meta.title.to_string(),
                summary: meta.summary,
                entries,
                tip,
            });
        }
    }

    // Any future feature with commands that isn't listed in KNOWN_CATEGORIES still shows up.
    let mut extras: Vec<(&'static str, Vec<CommandEntry>)> = by_feature.into_iter().collect();
    extras.sort_by_key(|(name, _)| *name);
    for (feature, entries) in extras {
        if !entries.is_empty() {
            categories.push(Category {
                key: feature.to_string(),
                emoji: "🧩",
                title: title_case(feature),
                summary: "Additional bot commands",
                entries,
                tip: None,
            });
        }
    }

    categories
}

/// Metadata for features that contribute chat tools to `✨ Ask Vivy (Chat Tools)`.
pub const CHAT_TOOL_CANDIDATES: &[(&str, &str, &str)] = &[
    (
        "chat",
        "Server Search, Polls & Info",
        "Search server history, read recent/pinned messages & events, inspect avatars/emoji, react, and create native Discord polls",
    ),
    (
        "cards",
        "Interactive Cards",
        "Polls, RSVPs, claimable checklists, live counters, reveal cards, and team lobbies",
    ),
    (
        "sandbox",
        "Code Sandbox & Live Pages",
        "Run Python/Bash/Node in an isolated gVisor workspace for charts, audio/video/MIDI DSP, offline Kokoro TTS, PDFs, Playwright browsing, and live interactive web pages",
    ),
    (
        "drawing",
        "Draw & Edit Pictures",
        "Generate new artwork or edit images posted in chat or saved in `/workspace`",
    ),
    (
        "music",
        "Generate & Edit Music",
        "Compose and iteratively edit full songs with Google Lyria 4",
    ),
    (
        "voice",
        "Voice Messages & MP3s",
        "Send spoken Discord voice messages, attach MP3s, or save voiceovers straight into `/workspace`",
    ),
    (
        "physics",
        "3D Physics & Dice",
        "Simulate custom 3D MuJoCo physics scenes or roll 3D physics dice",
    ),
    (
        "routines",
        "Scheduled Routines",
        "Create recurring checks, alerts, or periodic summaries in this channel",
    ),
    (
        "reminders",
        "Natural Reminders",
        "Set one-off or repeating reminders with attached images",
    ),
    (
        "wheel",
        "Movie Wheel",
        "Check current movie wheel standings, pot, bets, and player balances",
    ),
    (
        "games",
        "Game Leaderboards",
        "Check server leaderboards or personal records for Hunger Games, Connect 4, Jenga, and Who Said It?",
    ),
    (
        "snails",
        "Snail Leaderboard",
        "Check the server's repost (snail) leaderboard, member counts, or recent caught snails",
    ),
    (
        "memory",
        "Memory & Recall",
        "Remember notes about the server and recall past facts semantically",
    ),
    (
        "tinyfish",
        "Web & Reddit Search",
        "Search the web and read pages (including Reddit threads)",
    ),
    (
        "antigravity",
        "Antigravity Subagent (Owner)",
        "Delegate multi-step research, coding, data analysis, and interactive page builds",
    ),
];

fn enabled_chat_tool_entries(
    bot: &BotCtx,
    guild: Option<GuildId>,
    channel: ChannelId,
    thread_parent: Option<ChannelId>,
    caller: UserId,
) -> Vec<CommandEntry> {
    let features_with_tools: HashSet<&'static str> = bot
        .features
        .iter()
        .filter(|f| !f.tools().is_empty())
        .map(|f| f.name())
        .collect();
    let is_owner = bot.is_owner(caller);
    filter_chat_tool_entries(&features_with_tools, is_owner, |feature| {
        bot.allows_with_parent(feature, guild, channel, thread_parent)
    })
}

fn filter_chat_tool_entries(
    features_with_tools: &HashSet<&'static str>,
    is_owner: bool,
    allows: impl Fn(&str) -> bool,
) -> Vec<CommandEntry> {
    CHAT_TOOL_CANDIDATES
        .iter()
        .filter(|(feature, _, _)| {
            if *feature == "antigravity" && !is_owner {
                return false;
            }
            features_with_tools.contains(feature) && allows(feature)
        })
        .map(|(feature, title, desc)| CommandEntry {
            syntax: (*title).to_string(),
            description: (*desc).to_string(),
            is_app: false,
            is_admin: false,
            tool_feature: Some(feature),
        })
        .collect()
}

fn title_case(snake: &str) -> String {
    snake
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn clamp_text(text: String) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        return text;
    }
    let mut clipped: String = text.chars().take(MAX_TEXT_CHARS - 20).collect();
    if let Some(nl) = clipped.rfind('\n') {
        clipped.truncate(nl);
    }
    clipped.push_str("\n-# *(trimmed)*");
    clipped
}

/// Builds the Components V2 help card for either the overview or one chosen category.
fn render_card(
    bot_name: &str,
    categories: &[Category],
    selected: &str,
    in_dashboard: bool,
) -> Draft {
    let prefix = if in_dashboard { "help:d:" } else { "help:" };
    let active = if selected == OVERVIEW_KEY {
        None
    } else {
        categories.iter().find(|c| c.key == selected)
    };
    let active_key = active.map(|c| c.key.as_str()).unwrap_or(OVERVIEW_KEY);

    let body = match active {
        None => render_overview_text(bot_name, categories),
        Some(cat) => render_category_text(cat),
    };

    let mut options = Vec::with_capacity(categories.len() + 1);
    options.push(
        menu_option("All Categories (Overview)", OVERVIEW_KEY)
            .emoji(emoji("🏠"))
            .description("See every command category at a glance")
            .default(active_key == OVERVIEW_KEY),
    );
    for cat in categories.iter().take(24) {
        let count_label = if cat.key == CHAT_TOOLS_KEY {
            count(cat.entries.len(), "tool")
        } else {
            count(cat.entries.len(), "command")
        };
        let desc = crate::util::shorten(&format!("{} ({count_label})", cat.summary), 100);
        options.push(
            menu_option(crate::util::shorten(&cat.title, 100), &cat.key)
                .emoji(emoji(cat.emoji))
                .description(desc)
                .default(active_key == cat.key),
        );
    }

    let select =
        menu(format!("{prefix}cat"), options).placeholder("Select a category to see its commands…");

    let mut children = vec![v2_text(clamp_text(body)), v2_separator(), menu_row(select)];

    let has_dashboard = categories.iter().any(|c| c.key == "dashboard");

    if let Some(cat) = active {
        let mut row = vec![
            button(
                format!("{prefix}home"),
                "All Categories",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🏠")),
        ];
        if in_dashboard {
            row.push(dashboard_back_button());
        } else if cat.key == "dashboard" {
            row.push(
                button("dashboard:home", "Open Dashboard", ButtonStyle::Primary).emoji(emoji("🎛️")),
            );
        }
        children.push(buttons(row));
    } else if !categories.is_empty() {
        let show_dash_btn = in_dashboard || has_dashboard;
        let limit = if show_dash_btn {
            MAX_QUICK_JUMP_BUTTONS.saturating_sub(1)
        } else {
            MAX_QUICK_JUMP_BUTTONS
        };
        let mut row: Vec<_> = categories
            .iter()
            .filter(|cat| cat.key != "dashboard")
            .take(limit)
            .map(|cat| {
                let short_title = if cat.key == CHAT_TOOLS_KEY {
                    "Ask Vivy".to_string()
                } else {
                    crate::util::shorten(&cat.title, 24)
                };
                button(
                    format!("{prefix}jump:{}", cat.key),
                    short_title,
                    ButtonStyle::Secondary,
                )
                .emoji(emoji(cat.emoji))
            })
            .collect();
        if in_dashboard {
            row.push(dashboard_back_button());
        } else if has_dashboard {
            row.push(
                button("dashboard:home", "Open Dashboard", ButtonStyle::Primary).emoji(emoji("🎛️")),
            );
        }
        if !row.is_empty() {
            children.push(buttons(row));
        }
    } else if in_dashboard {
        children.push(buttons([dashboard_back_button()]));
    }

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(VIVY_TEAL), children)])
        .allowed_mentions(no_pings())
}

/// Picks 3–4 concrete `@Vivy` example prompts matching features actually enabled here.
fn overview_examples(bot_name: &str, categories: &[Category]) -> Vec<String> {
    let enabled_tools: HashSet<&str> = categories
        .iter()
        .find(|c| c.key == CHAT_TOOLS_KEY)
        .into_iter()
        .flat_map(|c| c.entries.iter().filter_map(|e| e.tool_feature))
        .collect();
    let has_cat = |key: &str| categories.iter().any(|c| c.key == key);
    let has_chat = has_cat(CHAT_TOOLS_KEY) || has_cat("chat");
    if !has_chat {
        return Vec::new();
    }

    let pool: &[(&str, &str)] = &[
        ("cards", "make an anonymous poll for movie night"),
        ("drawing", "draw a cozy rainy cafe in pixel art"),
        (
            "music",
            "write a 90-second synthwave song about rainy nights",
        ),
        ("reminders", "remind me in 30m to check the oven"),
        ("sandbox", "chart this CSV and publish an interactive page"),
        ("physics", "roll 2d20 with advantage"),
        ("routines", "check this page every morning at 9"),
        ("tinyfish", "search Reddit for cozy co-op games"),
        ("voice", "say good night in a voice message"),
        ("wheel", "who's leading the movie wheel?"),
    ];

    let mut examples = Vec::new();
    for (feature, prompt) in pool {
        if enabled_tools.contains(feature) || has_cat(feature) {
            examples.push(format!("`@{bot_name} {prompt}`"));
            if examples.len() == 4 {
                break;
            }
        }
    }
    if examples.len() < 3 && has_cat("chat") {
        let fallbacks = [
            "what happened here earlier?",
            "explain what this link is about",
            "translate that last message",
        ];
        for prompt in fallbacks {
            if examples.len() >= 3 {
                break;
            }
            examples.push(format!("`@{bot_name} {prompt}`"));
        }
    }
    examples
}

fn render_overview_text(bot_name: &str, categories: &[Category]) -> String {
    if categories.is_empty() {
        return format!("## 📖 {bot_name} Help\nNo commands are enabled in this channel.");
    }
    let mut out = format!("## 📖 {bot_name} Help\n");
    let examples = overview_examples(bot_name, categories);
    if !examples.is_empty() {
        out.push_str(&format!("**Try asking @{bot_name}:**\n"));
        for ex in examples {
            out.push_str(&format!("• {ex}\n"));
        }
        out.push('\n');
    }
    out.push_str("Pick a category below or jump straight in:\n\n");
    for cat in categories {
        let count_label = if cat.key == CHAT_TOOLS_KEY {
            count(cat.entries.len(), "tool")
        } else {
            count(cat.entries.len(), "command")
        };
        out.push_str(&format!(
            "{} **{}** — {} *({count_label})*\n",
            cat.emoji, cat.title, cat.summary
        ));
    }
    out.push_str(
        "\n-# `<arg>` = required · `[arg]` = optional · React ❌ to delete or 🔁 to retry a reply",
    );
    out
}

fn render_category_text(cat: &Category) -> String {
    let mut out = format!("## {} {}\n{}\n\n", cat.emoji, cat.title, cat.summary);

    let slash_or_tools: Vec<&CommandEntry> = cat.entries.iter().filter(|e| !e.is_app).collect();
    let app_cmds: Vec<&CommandEntry> = cat.entries.iter().filter(|e| e.is_app).collect();

    for entry in &slash_or_tools {
        let badge = if entry.is_admin { " *(Admin)*" } else { "" };
        if cat.key == CHAT_TOOLS_KEY {
            out.push_str(&format!(
                "• **{}**{badge} — {}\n",
                entry.syntax, entry.description
            ));
        } else if entry.description.is_empty() {
            out.push_str(&format!("• `{}`{badge}\n", entry.syntax));
        } else {
            out.push_str(&format!(
                "• `{}`{badge} — {}\n",
                entry.syntax, entry.description
            ));
        }
    }

    if !app_cmds.is_empty() {
        if !slash_or_tools.is_empty() {
            out.push('\n');
        }
        out.push_str("**Right-click a message → Apps:**\n");
        for entry in app_cmds {
            let name = entry
                .syntax
                .strip_prefix("Apps → ")
                .unwrap_or(&entry.syntax);
            out.push_str(&format!("• **{name}** — {}\n", entry.description));
        }
    }

    if let Some(tip) = cat.tip {
        out.push_str(&format!("\n-# 💡 {tip}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;
    use twilight_model::channel::message::component::Component;

    use super::*;
    use crate::features;

    fn sample_categories(is_admin: bool) -> Vec<Category> {
        let mut by_feature: HashMap<&'static str, Vec<CommandEntry>> = HashMap::new();
        for feature in features::all() {
            let name = feature.name();
            if name == "help" {
                continue;
            }
            for cmd in feature.commands() {
                let entries: Vec<CommandEntry> = entries_from_definition(&cmd.definition)
                    .into_iter()
                    .filter(|e| is_admin || !e.is_admin)
                    .collect();
                if !entries.is_empty() {
                    by_feature.entry(name).or_default().extend(entries);
                }
            }
        }
        KNOWN_CATEGORIES
            .iter()
            .filter_map(|meta| {
                let entries = by_feature.remove(meta.key)?;
                (!entries.is_empty()).then(|| Category {
                    key: meta.key.to_string(),
                    emoji: meta.emoji,
                    title: meta.title.to_string(),
                    summary: meta.summary,
                    entries,
                    tip: if is_admin {
                        meta.admin_tip.or(meta.tip)
                    } else {
                        meta.tip
                    },
                })
            })
            .collect()
    }

    #[test]
    fn discovers_all_registered_feature_commands_and_subcommands() {
        let cats = sample_categories(true);
        let user_cats = sample_categories(false);
        let user_wheel = user_cats
            .iter()
            .find(|c| c.key == "wheel")
            .expect("wheel category for regular users");
        assert!(
            !user_wheel
                .entries
                .iter()
                .any(|e| e.syntax.contains("/wheel admin")),
            "regular users should not see /wheel admin in ephemeral /help"
        );
        let user_snails = user_cats
            .iter()
            .find(|c| c.key == "snails")
            .expect("snails category for regular users");
        assert!(
            user_snails
                .entries
                .iter()
                .any(|e| e.syntax == "/snails [tab] [user]"),
            "snails should be a single flat command: {:?}",
            user_snails.entries
        );
        let games = cats
            .iter()
            .find(|c| c.key == "games")
            .expect("games category");
        let syntaxes: Vec<&str> = games.entries.iter().map(|e| e.syntax.as_str()).collect();
        assert!(
            syntaxes.iter().any(|s| s.starts_with("/games connect4")),
            "expected connect4 in games help: {syntaxes:?}"
        );
        assert!(
            syntaxes
                .iter()
                .any(|s| s.starts_with("/games leaderboard [game]")),
            "expected leaderboard with optional [game] in games help: {syntaxes:?}"
        );
        assert!(
            !syntaxes.iter().any(|s| s.contains("resetleaderboard")),
            "resetleaderboard should be removed: {syntaxes:?}"
        );

        let chat = cats
            .iter()
            .find(|c| c.key == "chat")
            .expect("chat category");
        assert!(
            chat.entries
                .iter()
                .any(|e| e.is_app && e.syntax.contains("Explain this"))
        );
        assert!(
            !chat.entries.iter().any(|e| e.syntax.contains("Catch")),
            "catch-up commands should be removed"
        );

        let dash = cats
            .iter()
            .find(|c| c.key == "dashboard")
            .expect("dashboard category");
        assert!(
            dash.entries
                .iter()
                .any(|e| e.syntax.starts_with("/dashboard")),
            "expected /dashboard in dashboard help: {:?}",
            dash.entries
        );
    }

    #[test]
    fn v2_overview_and_category_cards_satisfy_invariants() {
        let cats = sample_categories(true);
        let overview = render_card("Vivy", &cats, OVERVIEW_KEY, false);
        assert!(overview.content.is_none());
        assert!(overview.embeds.is_none());
        let flags = overview.flags.expect("flags");
        assert!(flags.contains(MessageFlags::IS_COMPONENTS_V2));
        assert!(flags.contains(MessageFlags::EPHEMERAL));

        let Component::Container(container) = &overview.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        // Overview has text, separator, select menu, and quick-jump buttons.
        assert_eq!(container.components.len(), 4);
        let Component::TextDisplay(overview_td) = &container.components[0] else {
            panic!("expected overview TextDisplay");
        };
        assert!(overview_td.content.contains("Try asking @Vivy:"));

        // Standalone help overview includes the direct Open Dashboard quick button when enabled.
        let oj = serde_json::to_value(overview.components.unwrap()).unwrap();
        let overview_btns = oj[0]["components"][3]["components"].as_array().unwrap();
        assert_eq!(overview_btns.last().unwrap()["custom_id"], "dashboard:home");
        assert_eq!(overview_btns.last().unwrap()["label"], "Open Dashboard");

        // Dashboard-embedded help adds the Dashboard back button and prefixes IDs with `help:d:`.
        let dash_overview = render_card("Vivy", &cats, OVERVIEW_KEY, true);
        let dj = serde_json::to_value(dash_overview.components.unwrap()).unwrap();
        let dash_btns = dj[0]["components"][3]["components"].as_array().unwrap();
        assert_eq!(dash_btns.last().unwrap()["custom_id"], "dashboard:home");

        // Viewing the Dashboard category inside standalone /help also offers Open Dashboard.
        let dash_cat = render_card("Vivy", &cats, "dashboard", false);
        let dcj = serde_json::to_value(dash_cat.components.unwrap()).unwrap();
        let dc_btns = dcj[0]["components"][3]["components"].as_array().unwrap();
        assert_eq!(dc_btns.len(), 2);
        assert_eq!(dc_btns[1]["custom_id"], "dashboard:home");

        // Drilling into a category adds the "All Categories" back button and lists commands.
        let wheel_card = render_card("Vivy", &cats, "wheel", false);
        let Component::Container(w_container) = &wheel_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        assert_eq!(w_container.components.len(), 4);
        let Component::TextDisplay(td) = &w_container.components[0] else {
            panic!("expected TextDisplay");
        };
        assert!(td.content.contains("/wheel status"));
        assert!(td.content.contains("/wheel admin` *(Admin)*"));
        assert!(!td.content.contains("/wheel status` *(Admin)*"));
        assert!(td.content.chars().count() <= MAX_TEXT_CHARS);
    }

    #[test]
    fn chat_tool_filtering_respects_registered_tools_and_owner_gate() {
        let registered: HashSet<&'static str> =
            ["cards", "wheel", "games", "antigravity", "reminders"]
                .into_iter()
                .collect();

        // Non-owner sees enabled registered tools (including wheel & games) but not antigravity or unconfigured drawing.
        let regular = filter_chat_tool_entries(&registered, false, |_| true);
        let regular_features: Vec<&str> = regular.iter().filter_map(|e| e.tool_feature).collect();
        assert!(regular_features.contains(&"wheel"));
        assert!(regular_features.contains(&"games"));
        assert!(regular_features.contains(&"cards"));
        assert!(!regular_features.contains(&"drawing"));
        assert!(!regular_features.contains(&"antigravity"));

        // Owner sees antigravity when enabled and registered.
        let owner = filter_chat_tool_entries(&registered, true, |_| true);
        let owner_features: Vec<&str> = owner.iter().filter_map(|e| e.tool_feature).collect();
        assert!(owner_features.contains(&"antigravity"));
    }

    #[test]
    fn translate_copy_and_app_only_category_spacing_and_autocomplete() {
        assert_eq!(
            message_app_description("Translate this"),
            "Translate a message into your Discord language"
        );

        let cats = sample_categories(true);
        let media = cats
            .iter()
            .find(|c| c.key == "media_studio")
            .expect("media_studio category");
        let rendered = render_category_text(media);
        assert!(
            !rendered.contains("\n\n\n"),
            "app-only category must not have triple newline:\n{rendered}"
        );

        let choices = category_choices(&cats, "game");
        assert_eq!(choices.len(), 1);
        assert_eq!(resolve_category_selection(&cats, Some("games")), "games");
        assert_eq!(
            resolve_category_selection(&cats, Some("Movie Wheel")),
            "wheel"
        );
        assert_eq!(
            resolve_category_selection(&cats, Some("nonexistent")),
            OVERVIEW_KEY
        );
    }

    #[test]
    fn dashboard_tabs_descriptor_matches_help() {
        let tab = help_tab();
        assert_eq!(tab.key, "help");
        assert_eq!(tab.emoji, "❓");
        assert_eq!(tab.label, "Help");
        assert_eq!(tab.order, 55);
        assert_eq!(tab.group, DashboardGroup::Personal);
    }
}
