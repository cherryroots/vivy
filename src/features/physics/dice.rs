//! 3D Physics Dice Tray: `/roll` slash command and `roll_physics_dice` chat tool.
//!
//! Parses standard dice notation (`d20`, `4d6`, `2d6+3`, `1d8-1`, `coin`, `3 coins`,
//! `d6 + d20`), drops physical 3D dice into a MuJoCo wooden tray via `scripts/mujoco_dice.py`,
//! reads each die's actual resting face, and attaches the rendered MP4 video.

use anyhow::Context as _;
use serde::Deserialize;
use serde_json::{Value, json};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::message::component::{ButtonStyle, Component};
use twilight_model::http::interaction::{InteractionResponse, InteractionResponseType};

use crate::ai::{ReplyFile, ToolDef, ToolReply};
use crate::core::interaction::{ComponentInteraction, Respond as _, Response, create_response};
use crate::core::{BotCtx, Command, CommandCtx, Result, user_error};
use crate::util::discord::{Draft, button, buttons, emoji};
use crate::util::mujoco::{Runner, run_script};

pub const TOOL_NAME: &str = "roll_physics_dice";
pub const MAX_DICE: usize = 8;
pub const MAX_MODIFIER: i32 = 10_000;
pub const VALID_SIDES: [u32; 7] = [2, 4, 6, 8, 10, 12, 20];

const SCRIPT_PATH: &str = "scripts/mujoco_dice.py";
const MAX_CUSTOM_ID_LEN: usize = 100;

/// How multiple dice are combined when computing the roll total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeepMode {
    /// Sum every rolled die (default).
    #[default]
    All,
    /// Advantage: keep the highest rolled die.
    Highest,
    /// Disadvantage: keep the lowest rolled die.
    Lowest,
}

/// Parsed dice roll specification: individual dice (by side count), keep mode, plus a flat modifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiceSpec {
    /// Cleaned input expression (e.g. `"2d6+3"` or `"2d20 adv"`).
    pub expr: String,
    /// Side count for each die to drop into the tray (`2` is a coin flip).
    pub dice: Vec<u32>,
    /// Flat bonus or penalty added to the numeric total.
    pub modifier: i32,
    /// Whether to sum all dice or keep highest/lowest (`adv` / `dis`).
    pub keep: KeepMode,
}

/// One settled die returned by `scripts/mujoco_dice.py`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DieResult {
    pub sides: u32,
    pub value: u32,
    pub label: String,
}

/// Complete result of a physical dice roll: formatted summary and rendered MP4.
#[derive(Debug, Clone)]
pub struct RollOutcome {
    pub summary: String,
    pub video_mp4: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct ScriptOutput {
    ok: bool,
    #[serde(default)]
    rolls: Vec<DieResult>,
    #[serde(default)]
    error: Option<String>,
}

/// Parses dice notation into a [`DiceSpec`].
///
/// Supported forms (case-insensitive, spaces ignored around `+`/`-`):
/// - `"d20"`, `"2d20"`, `"4d6"`
/// - `"2d6+3"`, `"1d8-1"`
/// - `"d20 adv"`, `"2d20 adv"`, `"d20+5 dis"`, `"adv"`, `"dis"`
/// - `"coin"`, `"3 coins"`, `"flip"`
/// - `"d6 + d20"`, `"d20 + 2d6 + coin + 4"`
///
/// Enforces at most [`MAX_DICE`] (8) dice total and valid sides (`2, 4, 6, 8, 10, 12, 20`).
pub fn parse_dice_expr(expr: &str) -> std::result::Result<DiceSpec, String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(
            "Give a dice expression like `d20`, `2d6+3`, `2d20 adv`, `coin`, or `d6 + d20`."
                .to_string(),
        );
    }

    let (body, mut keep) = strip_keep_suffix(trimmed);
    let terms = split_signed_terms(body)?;
    let mut dice: Vec<u32> = Vec::new();
    let mut modifier: i64 = 0;

    for (sign, raw_term) in terms {
        let term = raw_term.trim();
        if term.is_empty() {
            return Err(format!("Incomplete dice expression: `{trimmed}`."));
        }
        let lower = term.to_ascii_lowercase();

        // Standalone advantage/disadvantage terms (e.g. "adv", "adv+3", "dis-1")
        if let Some(mode) = parse_keep_keyword(&lower) {
            if sign < 0 {
                return Err(
                    "Subtracting dice isn't supported — use `adv` or `dis` with `+/-` modifiers (like `adv+3`)."
                        .to_string(),
                );
            }
            if keep != KeepMode::All && keep != mode {
                return Err(
                    "Pick either advantage (`adv`) or disadvantage (`dis`), not both.".to_string(),
                );
            }
            keep = mode;
            push_dice(&mut dice, 2, 20)?;
            continue;
        }

        // Coin terms: "coin", "coins", "a coin", "flip", "3 coins", "3coins", "2 coin"
        if let Some(count) = parse_coin_term(&lower)? {
            if sign < 0 {
                return Err(
                    "You can't subtract coins — only add them or use flat +/- modifiers."
                        .to_string(),
                );
            }
            push_dice(&mut dice, count, 2)?;
            continue;
        }

        // Standard NdS / dS terms
        if let Some((count_str, sides_str)) = lower.split_once('d') {
            if sign < 0 {
                return Err(
                    "Subtracting dice isn't supported — use `+` between dice and `+/-` for flat modifiers (like `2d6-1`)."
                        .to_string(),
                );
            }
            let count: usize = if count_str.trim().is_empty() {
                1
            } else {
                count_str.trim().parse::<usize>().map_err(|_| {
                    format!("Couldn't read the dice count in `{term}`. Try something like `2d6`.")
                })?
            };
            if count == 0 {
                return Err(format!("You need at least 1 die in `{term}`."));
            }
            let sides: u32 = sides_str.trim().parse::<u32>().map_err(|_| {
                format!(
                    "Couldn't read the die size in `{term}`. Valid dice: d2 (coin), d4, d6, d8, d10, d12, d20."
                )
            })?;
            if !VALID_SIDES.contains(&sides) {
                return Err(format!(
                    "Unsupported die `d{sides}`. Valid dice are d2 (coin), d4, d6, d8, d10, d12, and d20."
                ));
            }
            push_dice(&mut dice, count, sides)?;
            continue;
        }

        // Flat integer modifier
        let value: i64 = lower.parse::<i64>().map_err(|_| {
            format!(
                "Couldn't understand `{term}` in `{trimmed}`. Try `d20`, `2d6+3`, `2d20 adv`, `3 coins`, or `d6 + d20`."
            )
        })?;
        let signed = value.checked_mul(i64::from(sign)).ok_or_else(|| {
            format!("Modifier must be between -{MAX_MODIFIER} and +{MAX_MODIFIER}.")
        })?;
        modifier = modifier.checked_add(signed).ok_or_else(|| {
            format!("Modifier must be between -{MAX_MODIFIER} and +{MAX_MODIFIER}.")
        })?;
    }

    if dice.is_empty() {
        return Err(
            "Include at least one die or coin to roll (for example `d20`, `2d6+3`, or `coin`)."
                .to_string(),
        );
    }

    // `d20 adv` / `d20 dis` with a single die automatically rolls 2 of that die.
    if keep != KeepMode::All && dice.len() == 1 {
        let sides = dice[0];
        push_dice(&mut dice, 1, sides)?;
    }

    if !(-i64::from(MAX_MODIFIER)..=i64::from(MAX_MODIFIER)).contains(&modifier) {
        return Err(format!(
            "Modifier must be between -{MAX_MODIFIER} and +{MAX_MODIFIER}."
        ));
    }

    Ok(DiceSpec {
        expr: trimmed.to_string(),
        dice,
        modifier: modifier as i32,
        keep,
    })
}

fn parse_keep_keyword(lower: &str) -> Option<KeepMode> {
    match lower {
        "adv" | "advantage" => Some(KeepMode::Highest),
        "dis" | "disadv" | "disadvantage" => Some(KeepMode::Lowest),
        _ => None,
    }
}

/// Strips a trailing whitespace-separated `adv` / `advantage` / `dis` / `disadvantage`
/// keyword from `input`, leaving standalone `"adv"` / `"dis"` intact for term parsing.
fn strip_keep_suffix(input: &str) -> (&str, KeepMode) {
    let Some((head, tail)) = input.rsplit_once(char::is_whitespace) else {
        return (input, KeepMode::All);
    };
    let head = head.trim_end();
    if head.is_empty() {
        return (input, KeepMode::All);
    }
    match parse_keep_keyword(&tail.to_ascii_lowercase()) {
        Some(mode) => (head, mode),
        None => (input, KeepMode::All),
    }
}

/// Splits an expression on `+` and `-` into `(sign, term)` pairs.
fn split_signed_terms(input: &str) -> std::result::Result<Vec<(i32, &str)>, String> {
    let mut terms = Vec::new();
    let mut sign: i32 = 1;
    let mut start = 0;

    for (idx, ch) in input.char_indices() {
        if ch == '+' || ch == '-' {
            let slice = input[start..idx].trim();
            if !slice.is_empty() {
                terms.push((sign, slice));
            } else if !terms.is_empty() || start > 0 {
                return Err(format!("Unexpected `{ch}` in `{input}`."));
            }
            sign = if ch == '+' { 1 } else { -1 };
            start = idx + ch.len_utf8();
        }
    }

    let tail = input[start..].trim();
    if tail.is_empty() {
        return Err(format!("Incomplete expression `{input}`."));
    }
    terms.push((sign, tail));
    Ok(terms)
}

/// Recognizes coin phrases (`"coin"`, `"a coin"`, `"flip"`, `"3 coins"`, `"3coins"`).
/// Returns `Ok(Some(count))` when matched, `Ok(None)` when not a coin term.
fn parse_coin_term(lower: &str) -> std::result::Result<Option<usize>, String> {
    let trimmed = lower.trim();
    if matches!(
        trimmed,
        "coin" | "coins" | "a coin" | "flip" | "coinflip" | "coin flip"
    ) {
        return Ok(Some(1));
    }
    let rest = trimmed
        .strip_suffix("coins")
        .or_else(|| trimmed.strip_suffix("coin"));
    let Some(prefix) = rest else {
        return Ok(None);
    };
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return Ok(Some(1));
    }
    let count: usize = prefix
        .parse()
        .map_err(|_| format!("Couldn't read how many coins in `{trimmed}`."))?;
    if count == 0 {
        return Err("You need at least 1 coin to flip.".to_string());
    }
    Ok(Some(count))
}

fn push_dice(dice: &mut Vec<u32>, count: usize, sides: u32) -> std::result::Result<(), String> {
    if dice.len().saturating_add(count) > MAX_DICE {
        return Err(format!(
            "Too many dice (max {MAX_DICE} per roll so they all fit in the tray)."
        ));
    }
    for _ in 0..count {
        dice.push(sides);
    }
    Ok(())
}

/// Formats settled dice results into a concise Discord message with individual rolls,
/// modifier, total, and natural 20 / natural 1 callouts.
pub fn format_roll_result(spec: &DiceSpec, rolls: &[DieResult]) -> String {
    if rolls.is_empty() {
        return format!("Rolled `{}` — no dice landed.", spec.expr);
    }

    // Pure coin flips (only when not keeping highest/lowest via adv/dis)
    let all_coins = rolls.iter().all(|r| r.sides == 2);
    if all_coins && spec.modifier == 0 && spec.keep == KeepMode::All {
        if rolls.len() == 1 {
            return format!("🪙 **{}!**", rolls[0].label);
        }
        let labels: Vec<&str> = rolls.iter().map(|r| r.label.as_str()).collect();
        let heads = rolls.iter().filter(|r| r.label == "Heads").count();
        let tails = rolls.len() - heads;
        return format!(
            "🪙 **{}** ({heads} Heads, {tails} Tails)",
            labels.join(", ")
        );
    }

    // Advantage / Disadvantage: keep the single highest or lowest die.
    if spec.keep != KeepMode::All {
        let kept_idx = match spec.keep {
            KeepMode::Highest => rolls
                .iter()
                .enumerate()
                .max_by_key(|(_, r)| r.value)
                .map(|(i, _)| i)
                .unwrap_or(0),
            KeepMode::Lowest => rolls
                .iter()
                .enumerate()
                .min_by_key(|(_, r)| r.value)
                .map(|(i, _)| i)
                .unwrap_or(0),
            KeepMode::All => unreachable!(),
        };
        let kept = &rolls[kept_idx];
        let total = i64::from(kept.value)
            .checked_add(i64::from(spec.modifier))
            .unwrap_or_else(|| i64::from(kept.value).saturating_add(i64::from(spec.modifier)));
        let mode_label = match spec.keep {
            KeepMode::Highest => "Advantage",
            KeepMode::Lowest => "Disadvantage",
            KeepMode::All => unreachable!(),
        };
        let parts: Vec<String> = rolls
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let text = if r.sides == 2 {
                    format!("coin: {}", r.label)
                } else {
                    format!("d{}: {}", r.sides, r.label)
                };
                if i == kept_idx {
                    format!("**{text}**")
                } else {
                    format!("~~{text}~~")
                }
            })
            .collect();
        let mut breakdown = format!("{mode_label}: {}", parts.join(", "));
        if spec.modifier > 0 {
            breakdown.push_str(&format!(" + {}", spec.modifier));
        } else if spec.modifier < 0 {
            breakdown.push_str(&format!(" - {}", spec.modifier.unsigned_abs()));
        }
        let mut line = format!("🎲 Rolled `{}` → **{}** ({breakdown})", spec.expr, total);
        if kept.sides == 20 && kept.value == 20 {
            line.push_str(" ✨ **NATURAL 20!**");
        } else if kept.sides == 20 && kept.value == 1 {
            line.push_str(" 💀 **Natural 1!**");
        }
        return line;
    }

    let numeric_rolls: Vec<&DieResult> = rolls.iter().filter(|r| r.sides != 2).collect();

    let sum: i64 = if numeric_rolls.is_empty() {
        rolls.iter().map(|r| i64::from(r.value)).sum()
    } else {
        numeric_rolls.iter().map(|r| i64::from(r.value)).sum()
    };
    let total = sum
        .checked_add(i64::from(spec.modifier))
        .unwrap_or_else(|| sum.saturating_add(i64::from(spec.modifier)));

    let parts: Vec<String> = rolls
        .iter()
        .map(|r| {
            if r.sides == 2 {
                format!("coin: **{}**", r.label)
            } else {
                format!("d{}: **{}**", r.sides, r.label)
            }
        })
        .collect();

    let mut breakdown = parts.join(" + ");
    if spec.modifier > 0 {
        breakdown.push_str(&format!(" + {}", spec.modifier));
    } else if spec.modifier < 0 {
        breakdown.push_str(&format!(" - {}", spec.modifier.unsigned_abs()));
    }

    let mut line = if rolls.len() == 1 && spec.modifier == 0 {
        format!("🎲 Rolled `{}` → **{}**", spec.expr, total)
    } else {
        format!("🎲 Rolled `{}` → **{}** ({breakdown})", spec.expr, total)
    };

    // Natural 20 / Natural 1 callouts on d20 rolls
    let nat20s = rolls
        .iter()
        .filter(|r| r.sides == 20 && r.value == 20)
        .count();
    let nat1s = rolls
        .iter()
        .filter(|r| r.sides == 20 && r.value == 1)
        .count();
    if nat20s > 0 {
        line.push_str(" ✨ **NATURAL 20!**");
    }
    if nat1s > 0 {
        line.push_str(" 💀 **Natural 1!**");
    }

    line
}

// ---------------------------------------------------------------------------------------
// MuJoCo execution helper
// ---------------------------------------------------------------------------------------

/// Runs `scripts/mujoco_dice.py` for `expr`, reads the rendered MP4 bytes, and returns
/// the parsed [`RollOutcome`].
pub async fn run_dice_roll(
    runner: &Runner,
    expr: &str,
    max_video_bytes: usize,
) -> Result<RollOutcome> {
    let spec = parse_dice_expr(expr).map_err(user_error)?;
    run_dice_spec(runner, &spec, max_video_bytes).await
}

async fn run_dice_spec(
    runner: &Runner,
    spec: &DiceSpec,
    max_video_bytes: usize,
) -> Result<RollOutcome> {
    let dir = tempfile::tempdir().context("creating temp dir for dice render")?;
    let mp4_path = dir.path().join("dice_roll.mp4");

    let dice_json: Vec<Value> = spec
        .dice
        .iter()
        .map(|&sides| json!({ "sides": sides }))
        .collect();
    let payload = json!({
        "dice": dice_json,
        "output_mp4": mp4_path.to_string_lossy(),
    });

    let raw = run_script(runner, SCRIPT_PATH, &payload)
        .await
        .context("running 3D dice physics script")?;
    let parsed: ScriptOutput =
        serde_json::from_value(raw).context("reading dice physics script output")?;

    if !parsed.ok {
        let msg = parsed
            .error
            .unwrap_or_else(|| "dice simulation failed".to_string());
        anyhow::bail!("3D dice simulation error: {msg}");
    }

    let video_mp4 = tokio::fs::read(&mp4_path)
        .await
        .context("reading rendered dice MP4")?;
    if video_mp4.is_empty() {
        anyhow::bail!("rendered dice MP4 is empty");
    }
    if video_mp4.len() > max_video_bytes {
        anyhow::bail!(
            "rendered dice video is too large for Discord ({:.1} MB; limit {:.0} MB)",
            video_mp4.len() as f64 / (1024.0 * 1024.0),
            max_video_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    let summary = format_roll_result(spec, &parsed.rolls);
    Ok(RollOutcome { summary, video_mp4 })
}

/// Interactive follow-up buttons attached to `/roll` replies.
///
/// Uses `physics:roll:reroll:<expr>` for the Reroll button so its `custom_id` never collides
/// with the quick-preset buttons (`physics:roll:d20`, `physics:roll:2d6`, `physics:roll:coin`,
/// `physics:roll:2d20 adv`).
pub fn roll_buttons(spec: &DiceSpec) -> Vec<Component> {
    let mut row = Vec::new();
    let reroll_id = format!("physics:roll:reroll:{}", spec.expr);
    if reroll_id.len() <= MAX_CUSTOM_ID_LEN {
        row.push(button(reroll_id, "Reroll", ButtonStyle::Primary).emoji(emoji("🔄")));
    }
    row.push(button("physics:roll:d20", "d20", ButtonStyle::Secondary).emoji(emoji("🎲")));
    row.push(button("physics:roll:2d6", "2d6", ButtonStyle::Secondary).emoji(emoji("🎲")));
    row.push(button("physics:roll:coin", "Coin", ButtonStyle::Secondary).emoji(emoji("🪙")));
    if spec.dice.contains(&20) && row.len() < 5 {
        row.push(
            button("physics:roll:2d20 adv", "2d20 Adv", ButtonStyle::Secondary).emoji(emoji("✨")),
        );
    }
    vec![buttons(row)]
}

/// Handles clicks on `physics:roll:<expr>` (and `physics:roll:reroll:<expr>`) buttons.
pub async fn handle_component(
    ctx: &BotCtx,
    interaction: &ComponentInteraction,
    raw_expr: &str,
) -> Result<()> {
    let expr = raw_expr.strip_prefix("reroll:").unwrap_or(raw_expr);
    let spec = match parse_dice_expr(expr) {
        Ok(s) => s,
        Err(err) => {
            interaction
                .create_response(
                    ctx,
                    Response::Message(Draft::new().content(err).ephemeral()),
                )
                .await?;
            return Ok(());
        }
    };
    let settings: super::Settings = ctx.config.feature("physics")?;
    let max_video_bytes = ctx.upload_limit(interaction.guild_id);

    // Defer publicly so the reroll posts as its own message without overwriting the prior video.
    create_response(
        ctx,
        interaction.id,
        &interaction.token,
        &InteractionResponse {
            kind: InteractionResponseType::DeferredChannelMessageWithSource,
            data: None,
        },
    )
    .await?;

    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);
    match run_dice_spec(&runner, &spec, max_video_bytes).await {
        Ok(outcome) => {
            let draft = Draft::new()
                .content(outcome.summary)
                .file("dice-roll.mp4", outcome.video_mp4)
                .components(roll_buttons(&spec));
            interaction.edit_response(ctx, draft).await?;
        }
        Err(err) => {
            interaction
                .edit_response(
                    ctx,
                    Draft::new().content(format!("Couldn't roll `{}`: {err}", spec.expr)),
                )
                .await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Slash command: `/roll [expr]`
// ---------------------------------------------------------------------------------------

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "roll",
    desc = "Roll 3D physics dice in a tray (e.g. d20, 2d6+3, 3 coins)"
)]
pub struct RollCommand {
    /// Dice expression like d20, 4d6, 2d6+3, coin, or d6 + d20 (default: d20)
    expr: Option<String>,
}

/// The `/roll` slash command definition.
pub fn command() -> Command {
    Command::slash::<RollCommand>(|ctx| Box::pin(run_command(ctx)))
}

async fn run_command(ctx: CommandCtx) -> Result<()> {
    let args = ctx.parse::<RollCommand>()?;
    let expr = args.expr.as_deref().unwrap_or("d20");
    // Validate before deferring so bad expressions get an instant error reply.
    let spec = parse_dice_expr(expr).map_err(user_error)?;
    let settings: super::Settings = ctx.config_feature_physics()?;

    ctx.defer().await?;
    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);
    let max_video_bytes = ctx.bot.upload_limit(ctx.guild_id());
    let outcome = run_dice_spec(&runner, &spec, max_video_bytes).await?;

    ctx.send(
        Draft::new()
            .content(outcome.summary)
            .file("dice-roll.mp4", outcome.video_mp4)
            .components(roll_buttons(&spec)),
    )
    .await?;
    Ok(())
}

/// Small extension helper to keep `run_command` tidy.
trait PhysicsConfigExt {
    fn config_feature_physics(&self) -> Result<super::Settings>;
}

impl PhysicsConfigExt for CommandCtx {
    fn config_feature_physics(&self) -> Result<super::Settings> {
        self.bot.config.feature("physics")
    }
}

// ---------------------------------------------------------------------------------------
// Chat tool: `roll_physics_dice`
// ---------------------------------------------------------------------------------------

/// The `roll_physics_dice` chat tool definition.
pub fn tool_def() -> ToolDef {
    ToolDef {
        name: TOOL_NAME,
        description: "Roll real 3D physics dice (or flip coins) in a wooden MuJoCo dice tray and attach the MP4 video to your reply. Supports d2 (coin), d4, d6, d8, d10, d12, d20, modifiers, and combinations up to 8 dice total (e.g. \"d20\", \"4d6\", \"2d6+3\", \"3 coins\", \"d6 + d20\").",
        parameters: json!({
            "type": "object",
            "properties": {
                "expr": {
                    "type": "string",
                    "description": "Dice expression to roll, e.g. \"d20\", \"2d6+3\", \"coin\", \"3 coins\", or \"d6 + d20\"."
                }
            },
            "required": ["expr"]
        }),
    }
}

/// Runs the `roll_physics_dice` chat tool and returns a [`ToolReply`] with the attached MP4.
pub async fn run_tool(runner: &Runner, args: &Value, max_video_bytes: usize) -> Result<ToolReply> {
    let expr = args.get("expr").and_then(Value::as_str).unwrap_or("d20");
    let outcome = run_dice_roll(runner, expr, max_video_bytes).await?;
    Ok(ToolReply {
        text: format!(
            "{}\nThe 3D dice roll video is attached to your reply.",
            outcome.summary
        ),
        images: Vec::new(),
        files: vec![ReplyFile {
            name: "dice-roll.mp4".to_string(),
            data: outcome.video_mp4,
            note: format!("[3D dice roll] {}", outcome.summary),
        }],
        opened: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_dice_expressions() {
        assert_eq!(
            parse_dice_expr("d20").unwrap(),
            DiceSpec {
                expr: "d20".into(),
                dice: vec![20],
                modifier: 0,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("2d20").unwrap(),
            DiceSpec {
                expr: "2d20".into(),
                dice: vec![20, 20],
                modifier: 0,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("4d6").unwrap(),
            DiceSpec {
                expr: "4d6".into(),
                dice: vec![6, 6, 6, 6],
                modifier: 0,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("2d6+3").unwrap(),
            DiceSpec {
                expr: "2d6+3".into(),
                dice: vec![6, 6],
                modifier: 3,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("1d8-1").unwrap(),
            DiceSpec {
                expr: "1d8-1".into(),
                dice: vec![8],
                modifier: -1,
                keep: KeepMode::All,
            }
        );
    }

    #[test]
    fn parses_advantage_and_disadvantage() {
        assert_eq!(
            parse_dice_expr("adv").unwrap(),
            DiceSpec {
                expr: "adv".into(),
                dice: vec![20, 20],
                modifier: 0,
                keep: KeepMode::Highest,
            }
        );
        assert_eq!(
            parse_dice_expr("dis+4").unwrap(),
            DiceSpec {
                expr: "dis+4".into(),
                dice: vec![20, 20],
                modifier: 4,
                keep: KeepMode::Lowest,
            }
        );
        assert_eq!(
            parse_dice_expr("d20 adv").unwrap(),
            DiceSpec {
                expr: "d20 adv".into(),
                dice: vec![20, 20],
                modifier: 0,
                keep: KeepMode::Highest,
            }
        );
        assert_eq!(
            parse_dice_expr("2d20+5 dis").unwrap(),
            DiceSpec {
                expr: "2d20+5 dis".into(),
                dice: vec![20, 20],
                modifier: 5,
                keep: KeepMode::Lowest,
            }
        );
        assert!(parse_dice_expr("adv dis").is_err());

        let adv_out = format_roll_result(
            &parse_dice_expr("2d20+3 adv").unwrap(),
            &[
                DieResult {
                    sides: 20,
                    value: 20,
                    label: "20".into(),
                },
                DieResult {
                    sides: 20,
                    value: 1,
                    label: "1".into(),
                },
            ],
        );
        assert!(adv_out.contains("**23**"));
        assert!(adv_out.contains("Advantage"));
        assert!(adv_out.contains("~~d20: 1~~"));
        assert!(adv_out.contains("NATURAL 20"));
        assert!(!adv_out.contains("Natural 1"));

        let dis_out = format_roll_result(
            &parse_dice_expr("2d20 dis").unwrap(),
            &[
                DieResult {
                    sides: 20,
                    value: 20,
                    label: "20".into(),
                },
                DieResult {
                    sides: 20,
                    value: 1,
                    label: "1".into(),
                },
            ],
        );
        assert!(dis_out.contains("**1**"));
        assert!(dis_out.contains("Disadvantage"));
        assert!(dis_out.contains("~~d20: 20~~"));
        assert!(dis_out.contains("Natural 1"));
        assert!(!dis_out.contains("NATURAL 20"));
    }

    #[test]
    fn roll_buttons_have_unique_ids_and_include_adv_for_d20() {
        let check_unique = |spec: &DiceSpec| -> Vec<String> {
            let rows = roll_buttons(spec);
            assert_eq!(rows.len(), 1);
            let Component::ActionRow(row) = &rows[0] else {
                panic!("expected ActionRow");
            };
            let ids: Vec<String> = row
                .components
                .iter()
                .map(|c| match c {
                    Component::Button(b) => b.custom_id.clone().unwrap(),
                    _ => panic!("expected button"),
                })
                .collect();
            let unique: std::collections::HashSet<&String> = ids.iter().collect();
            assert_eq!(unique.len(), ids.len(), "duplicate custom_ids: {ids:?}");
            ids
        };

        let d20_ids = check_unique(&parse_dice_expr("d20").unwrap());
        assert_eq!(d20_ids.len(), 5);
        assert!(d20_ids.contains(&"physics:roll:2d20 adv".to_string()));

        let d6_ids = check_unique(&parse_dice_expr("2d6").unwrap());
        assert_eq!(d6_ids.len(), 4);
        assert!(!d6_ids.contains(&"physics:roll:2d20 adv".to_string()));
    }

    #[test]
    fn parses_coins_and_mixed_expressions() {
        assert_eq!(
            parse_dice_expr("coin").unwrap(),
            DiceSpec {
                expr: "coin".into(),
                dice: vec![2],
                modifier: 0,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("3 coins").unwrap(),
            DiceSpec {
                expr: "3 coins".into(),
                dice: vec![2, 2, 2],
                modifier: 0,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("d6 + d20").unwrap(),
            DiceSpec {
                expr: "d6 + d20".into(),
                dice: vec![6, 20],
                modifier: 0,
                keep: KeepMode::All,
            }
        );
        assert_eq!(
            parse_dice_expr("D20 + 2D6 + coin + 4 - 1").unwrap(),
            DiceSpec {
                expr: "D20 + 2D6 + coin + 4 - 1".into(),
                dice: vec![20, 6, 6, 2],
                modifier: 3,
                keep: KeepMode::All,
            }
        );
    }

    #[test]
    fn rejects_invalid_or_oversized_expressions() {
        assert!(parse_dice_expr("").is_err());
        assert!(parse_dice_expr("   ").is_err());
        assert!(parse_dice_expr("9d6").is_err());
        assert!(parse_dice_expr("5d6 + 4d6").is_err());
        assert!(parse_dice_expr("d7").is_err());
        assert!(parse_dice_expr("d100").is_err());
        assert!(parse_dice_expr("0d20").is_err());
        assert!(parse_dice_expr("+5").is_err());
        assert!(parse_dice_expr("2d6 - d4").is_err());
        assert!(parse_dice_expr("banana").is_err());
        assert!(parse_dice_expr("2d6+").is_err());
        // Overflow / out-of-bounds modifier expressions must be rejected without panicking.
        assert!(parse_dice_expr("d20 - 2147483647 - 1").is_err());
        assert!(parse_dice_expr("d20 + 2147483647").is_err());
        assert!(parse_dice_expr("d20 + 10001").is_err());
        assert!(parse_dice_expr("d20 - 10001").is_err());
        assert_eq!(parse_dice_expr("d20 + 10000").unwrap().modifier, 10_000);
        assert_eq!(parse_dice_expr("d20 - 10000").unwrap().modifier, -10_000);
    }

    #[test]
    fn format_roll_result_handles_extreme_modifiers_without_overflow() {
        let rolls = [DieResult {
            sides: 20,
            value: 15,
            label: "15".into(),
        }];
        let min_spec = DiceSpec {
            expr: "d20 - 2147483648".into(),
            dice: vec![20],
            modifier: i32::MIN,
            keep: KeepMode::All,
        };
        let min_out = format_roll_result(&min_spec, &rolls);
        assert!(min_out.contains("- 2147483648"));
        assert!(min_out.contains("**-2147483633**"));

        let max_spec = DiceSpec {
            expr: "d20 + 2147483647".into(),
            dice: vec![20],
            modifier: i32::MAX,
            keep: KeepMode::All,
        };
        let max_out = format_roll_result(&max_spec, &rolls);
        assert!(max_out.contains("+ 2147483647"));
        assert!(max_out.contains("**2147483662**"));
    }

    #[test]
    fn formats_single_multi_modifier_and_nat_callouts() {
        let nat20 = format_roll_result(
            &parse_dice_expr("d20").unwrap(),
            &[DieResult {
                sides: 20,
                value: 20,
                label: "20".into(),
            }],
        );
        assert!(nat20.contains("**20**"));
        assert!(nat20.contains("NATURAL 20"));

        let nat1 = format_roll_result(
            &parse_dice_expr("d20").unwrap(),
            &[DieResult {
                sides: 20,
                value: 1,
                label: "1".into(),
            }],
        );
        assert!(nat1.contains("**1**"));
        assert!(nat1.contains("Natural 1"));

        let with_mod = format_roll_result(
            &parse_dice_expr("2d6+3").unwrap(),
            &[
                DieResult {
                    sides: 6,
                    value: 5,
                    label: "5".into(),
                },
                DieResult {
                    sides: 6,
                    value: 4,
                    label: "4".into(),
                },
            ],
        );
        assert!(with_mod.contains("**12**"));
        assert!(with_mod.contains("d6: **5** + d6: **4** + 3"));

        let negative_mod = format_roll_result(
            &parse_dice_expr("1d8-1").unwrap(),
            &[DieResult {
                sides: 8,
                value: 6,
                label: "6".into(),
            }],
        );
        assert!(negative_mod.contains("**5**"));
        assert!(negative_mod.contains("- 1"));
    }

    #[test]
    fn formats_coin_flips() {
        let single = format_roll_result(
            &parse_dice_expr("coin").unwrap(),
            &[DieResult {
                sides: 2,
                value: 1,
                label: "Heads".into(),
            }],
        );
        assert_eq!(single, "🪙 **Heads!**");

        let multi = format_roll_result(
            &parse_dice_expr("3 coins").unwrap(),
            &[
                DieResult {
                    sides: 2,
                    value: 1,
                    label: "Heads".into(),
                },
                DieResult {
                    sides: 2,
                    value: 2,
                    label: "Tails".into(),
                },
                DieResult {
                    sides: 2,
                    value: 1,
                    label: "Heads".into(),
                },
            ],
        );
        assert_eq!(multi, "🪙 **Heads, Tails, Heads** (2 Heads, 1 Tails)");
    }

    #[test]
    fn slash_command_and_tool_metadata_are_valid() {
        let cmd = command().definition;
        assert_eq!(cmd.name, "roll");
        assert_eq!(cmd.options.len(), 1);
        assert_eq!(cmd.options[0].name, "expr");

        let tool = tool_def();
        assert_eq!(tool.name, "roll_physics_dice");
        assert_eq!(tool.parameters["required"][0], "expr");
    }
}
