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
    BotCtx, Command, CommandCtx, ComponentInteraction, Feature, Respond as _, Response, Result,
};
use crate::util::count;
use crate::util::discord::{
    ChannelId, Draft, GuildId, UserId, VIVY_TEAL, button, buttons, emoji, menu, menu_option,
    menu_row, no_pings, v2_container, v2_separator, v2_text,
};

const OVERVIEW_KEY: &str = "overview";
const CHAT_TOOLS_KEY: &str = "chat_tools";
const MAX_TEXT_CHARS: usize = 3900;
const MAX_QUICK_JUMP_BUTTONS: usize = 4;

pub struct Help;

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

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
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
            return Ok(());
        };

        let categories = build_categories(
            ctx,
            interaction.guild_id,
            interaction.channel_id,
            interaction.thread_parent_id,
            interaction.user.id,
        );
        let card = render_card(&ctx.bot_name, &categories, selected);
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
    let categories = build_categories(
        &ctx.bot,
        ctx.guild_id(),
        ctx.channel_id(),
        ctx.thread_parent_id(),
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
    let categories = build_categories(
        &ctx.bot,
        ctx.guild_id(),
        ctx.channel_id(),
        ctx.thread_parent_id(),
        ctx.author_id(),
    );
    let selected = resolve_category_selection(&categories, category.as_deref());
    let card = render_card(&ctx.bot.bot_name, &categories, selected);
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
}

/// Display order and friendly metadata for known feature categories.
const KNOWN_CATEGORIES: &[CategoryMeta] = &[
    CategoryMeta {
        key: "chat",
        emoji: "💬",
        title: "Chat & AI",
        summary: "Catch up, explain, translate, and chat with @Vivy",
        tip: Some(
            "Mention `@Vivy` anywhere to chat, reply to her messages to continue, or react with ❌ to delete / 🔁 to retry.",
        ),
    },
    CategoryMeta {
        key: "games",
        emoji: "🎮",
        title: "Games",
        summary: "Connect 4, 3D Jenga, Hunger Games, Who Said It?, and leaderboards",
        tip: Some(
            "Use `/games leaderboard` and pick a game to check server rankings or a member's record.",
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
    },
    CategoryMeta {
        key: "physics",
        emoji: "🎲",
        title: "Physics & Dice",
        summary: "3D physics dice tray and MuJoCo simulations",
        tip: Some(
            "You can also ask `@Vivy` to roll dice or simulate custom 3D physics scenes in chat.",
        ),
    },
    CategoryMeta {
        key: "reminders",
        emoji: "⏰",
        title: "Reminders & Timezone",
        summary: "Manage your reminders and local timezone",
        tip: Some("Quick shortcut: say `@Vivy remind me in 20 minutes to check the oven`."),
    },
    CategoryMeta {
        key: "routines",
        emoji: "🗓️",
        title: "Routines",
        summary: "View, pause, run, or cancel scheduled AI routines",
        tip: Some("Ask `@Vivy` in chat to set up a recurring check, summary, or watcher routine."),
    },
    CategoryMeta {
        key: "wheel",
        emoji: "🎡",
        title: "Movie Wheel",
        summary: "Movie night wheel, betting rounds, and balance history",
        tip: None,
    },
    CategoryMeta {
        key: "memory",
        emoji: "🧠",
        title: "Memory",
        summary: "Inspect or clear what Vivy remembers about this server",
        tip: None,
    },
    CategoryMeta {
        key: "snails",
        emoji: "🐌",
        title: "Snails (Reposts)",
        summary: "Repost detection leaderboard, recent catches, and checks",
        tip: Some("Right-click any message → **Apps → Check Snail** to check if it's a repost."),
    },
    CategoryMeta {
        key: "sandbox",
        emoji: "🌐",
        title: "Pages & Sandbox",
        summary: "Browse, pin, or delete published interactive pages",
        tip: Some(
            "Ask `@Vivy` in chat to run Python/Node/Bash or publish an interactive page, then manage pages with `/pages`.",
        ),
    },
];

fn message_app_description(name: &str) -> &'static str {
    match name {
        "Catch me up" => "Summarize everything posted in this channel since the chosen message",
        "Explain this" => "Explain a message, link, or image with context",
        "Translate this" => "Translate a message into your Discord language",
        "Check Snail" => "Check whether a message's link or image was already posted here",
        "Media Studio" => {
            "Quick-edit a message's video, audio, or image (Make GIF, Meme Caption, Trim/Speed, Mute, Rotate, Collage, or Transcribe)"
        }
        _ => "Right-click message App command",
    }
}

/// Whether `syntax` (a slash command or subcommand signature) requires bot admin status.
fn is_admin_command(syntax: &str) -> bool {
    let base = syntax.split(['<', '[']).next().unwrap_or(syntax).trim();
    matches!(
        base,
        "/games resetleaderboard"
            | "/memory delete"
            | "/snails reset"
            | "/snails backfill"
            | "/wheel add"
            | "/wheel movie"
            | "/wheel bet"
            | "/wheel reset"
    )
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
        let entries = entries_from_definition(&fc.command.definition);
        by_feature.entry(fc.feature).or_default().extend(entries);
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
            categories.push(Category {
                key: meta.key.to_string(),
                emoji: meta.emoji,
                title: meta.title.to_string(),
                summary: meta.summary,
                entries,
                tip: meta.tip,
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
const CHAT_TOOL_CANDIDATES: &[(&str, &str, &str)] = &[
    (
        "cards",
        "Interactive Cards",
        "Polls, RSVPs, claimable checklists, live counters, reveal cards, and team lobbies",
    ),
    (
        "sandbox",
        "Code Sandbox & Live Pages",
        "Run Python/Bash/Node in an isolated gVisor workspace for charts, media edits, PDFs, web scraping, and publish interactive web pages",
    ),
    (
        "drawing",
        "Draw & Edit Pictures",
        "Generate new artwork or edit images posted in chat",
    ),
    (
        "voice",
        "Voice Messages",
        "Send spoken Discord voice messages in Vivy's own voice",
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
        "Check server leaderboards or personal records for Hunger Games, Connect 4, and Jenga",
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
fn render_card(bot_name: &str, categories: &[Category], selected: &str) -> Draft {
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

    let select = menu("help:cat", options).placeholder("Select a category to see its commands…");

    let mut children = vec![v2_text(clamp_text(body)), v2_separator(), menu_row(select)];

    if active.is_some() {
        children.push(buttons([button(
            "help:home",
            "All Categories",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🏠"))]));
    } else if !categories.is_empty() {
        let jumps = categories.iter().take(MAX_QUICK_JUMP_BUTTONS).map(|cat| {
            let short_title = if cat.key == CHAT_TOOLS_KEY {
                "Ask Vivy".to_string()
            } else {
                crate::util::shorten(&cat.title, 24)
            };
            button(
                format!("help:jump:{}", cat.key),
                short_title,
                ButtonStyle::Secondary,
            )
            .emoji(emoji(cat.emoji))
        });
        children.push(buttons(jumps));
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
    out.push_str("\n-# `<arg>` = required · `[arg]` = optional");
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

    fn sample_categories() -> Vec<Category> {
        let mut by_feature: HashMap<&'static str, Vec<CommandEntry>> = HashMap::new();
        for feature in features::all() {
            let name = feature.name();
            if name == "help" {
                continue;
            }
            for cmd in feature.commands() {
                by_feature
                    .entry(name)
                    .or_default()
                    .extend(entries_from_definition(&cmd.definition));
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
                    tip: meta.tip,
                })
            })
            .collect()
    }

    #[test]
    fn discovers_all_registered_feature_commands_and_subcommands() {
        let cats = sample_categories();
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
                .any(|s| s.starts_with("/games leaderboard <game>")),
            "expected leaderboard with required <game> in games help: {syntaxes:?}"
        );
        assert!(
            syntaxes
                .iter()
                .any(|s| s.starts_with("/games resetleaderboard <game>")),
            "expected resetleaderboard with required <game> in games help: {syntaxes:?}"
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

        let sandbox = cats
            .iter()
            .find(|c| c.key == "sandbox")
            .expect("sandbox category");
        assert!(
            sandbox.entries.iter().any(|e| e.syntax == "/pages"),
            "expected /pages in sandbox help: {:?}",
            sandbox.entries
        );
    }

    #[test]
    fn v2_overview_and_category_cards_satisfy_invariants() {
        let cats = sample_categories();
        let overview = render_card("Vivy", &cats, OVERVIEW_KEY);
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

        // Drilling into a category adds the "All Categories" back button and lists commands.
        let games_card = render_card("Vivy", &cats, "games");
        let Component::Container(g_container) = &games_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        assert_eq!(g_container.components.len(), 4);
        let Component::TextDisplay(td) = &g_container.components[0] else {
            panic!("expected TextDisplay");
        };
        assert!(td.content.contains("/games connect4"));
        assert!(td.content.contains("resetleaderboard <game>` *(Admin)*"));
        assert!(!td.content.contains("/games connect4` *(Admin)*"));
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

        let cats = sample_categories();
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
}
