//! Drawing: Vivy draws pictures with OpenAI's GPT Image 2.6.
//!
//! Chat gets one tool, `draw_picture`: she writes a prompt, the picture is drawn with the
//! Image API (`ctx.ai.images`, see `ai/openai/images.rs`) and handed to chat as a file
//! of the answer ([`ToolReply::files`]), so it goes out on her reply, with her words.
//!
//! With `pictures` she picks what to draw from, in order (the first is the base):
//! `"message"` for the pictures in the asker's message and the message it replies to, a
//! Discord message link for the pictures of that message (one she found with search, say),
//! a custom emoji, a picture's own link, and anyone's profile picture by mention, ID or name
//! (`"me"` for her own). So she can change a picture ("put a hat on this", or replying to a
//! picture she drew: "make it night"), draw from one, or mix several ("put Cherry's cat in
//! Volt's picture").
//!
//! New pictures use `model` (Flare: fast, good for everyday pictures); pictures made from
//! others use `edit_model` (Sunburst: the most precise at edits). Each one's cost counts
//! toward OpenAI's spend as the job "drawing".
//!
//! - `store.rs`: what was drawn, for the monthly limits and the status
//!
//! It needs `OPENAI_TOKEN` in .env, whichever provider chats. Without it the tool isn't
//! offered.
//!
//! Other features draw through the same tool (`run_tool_with_pictures`), so the monthly
//! limits count their pictures too. They can pass arguments the chat model isn't told
//! about: `post: false` hands the picture back (in the reply's `images`) instead of posting
//! it, `job: "game_art"` counts its cost on a line of its own in OpenAI's spend, and with
//! that job `quality` picks how good it is. The Hunger Games use them, to post each round's
//! pictures with the round.

pub mod store;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use chrono::{DateTime, Datelike as _, NaiveDate, Utc};
use futures::stream::{self, StreamExt as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{PictureRequest, ReplyFile, ToolDef, ToolReply};
use crate::core::{Asker, BotCtx, Feature, Result, Stat, user_error};
use crate::util::discord::{Message, Page, get_message, get_messages};
use crate::util::media::{self, MediaKind, ModelImage};
use crate::util::message_links::{linked_message, parse_link};
use crate::util::people::{Lookup, profile_picture_cached};
use crate::util::search::snowflake_at;
use crate::util::{env_key, month_start};

const TOOL: &str = "draw_picture";
/// The most pictures sent along to draw from.
const MAX_PICTURES: usize = 4;
/// Profile pictures to draw from are fetched this many pixels wide.
const PROFILE_SIZE: u32 = 1024;
/// In `pictures`: the pictures in the asker's message and the one it replies to.
const FROM_MESSAGE: &str = "message";
/// How many messages before and after one of Vivy's answers are checked for its pictures.
const NEIGHBOURS: u16 = 4;
/// Custom emoji to draw from are fetched this many pixels wide.
const EMOJI_SIZE: u32 = 512;

/// `[features.drawing]` settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// For new pictures: "gpt-image-2.6-flare" or "gpt-image-2.6-sunburst".
    pub model: String,
    /// For pictures made from other pictures.
    pub edit_model: String,
    /// "low", "medium", "high", "xhigh" or "max". Higher is better and costs more.
    pub quality: String,
    /// "png", "jpeg" or "webp".
    pub format: String,
    /// "auto", or "low" for a less strict safety filter.
    pub moderation: String,
    /// The most pictures a month, all servers together. 0 for no limit.
    pub monthly_pictures: u64,
    /// The most pictures a month for one person, so nobody can use up `monthly_pictures`
    /// alone. 0 for no limit per person.
    pub per_user_monthly_pictures: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            model: "gpt-image-2.6-flare".to_string(),
            edit_model: "gpt-image-2.6-sunburst".to_string(),
            quality: "medium".to_string(),
            format: "png".to_string(),
            moderation: "auto".to_string(),
            monthly_pictures: 100,
            per_user_monthly_pictures: 20,
        }
    }
}

/// Whether `OPENAI_TOKEN` is set, which the Image API needs.
fn has_key() -> bool {
    env_key("OPENAI_TOKEN").is_some()
}

/// Start of next month in UTC as a Unix timestamp, for Discord `<t:ts:R>` reset timers.
fn next_month_start(now: DateTime<Utc>) -> i64 {
    let (year, month) = if now.month() == 12 {
        (now.year() + 1, 1)
    } else {
        (now.year(), now.month() + 1)
    };
    NaiveDate::from_ymd_opt(year, month, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc().timestamp())
        .unwrap_or_else(|| now.timestamp())
}

/// Why no picture can be drawn now: the month's pictures are used up, for everyone or for
/// the asker. `drawn` is this month's count and `by_asker` the asker's part of it.
fn over_limit(settings: &Settings, drawn: u64, by_asker: u64, reset_at: i64) -> Option<String> {
    let limit = settings.monthly_pictures;
    if limit > 0 && drawn >= limit {
        return Some(format!(
            "the month's pictures are used up ({drawn} of {limit}, all servers together; 0 remaining, resets <t:{reset_at}:R>). Tell the asker plainly, and don't draw with code instead."
        ));
    }
    let own = settings.per_user_monthly_pictures;
    if own > 0 && by_asker >= own {
        let global_left = if limit > 0 {
            format!(
                ", {} of {limit} overall remaining",
                limit.saturating_sub(drawn)
            )
        } else {
            String::new()
        };
        return Some(format!(
            "the asker has had their {own} pictures for this month ({by_asker} of {own} drawn, 0 remaining{global_left}; resets <t:{reset_at}:R>). Tell them plainly, and don't draw with code instead."
        ));
    }
    None
}

/// Compact allowance summary appended to tool output after drawing a picture.
fn remaining_allowance_note(
    settings: &Settings,
    drawn_after: u64,
    by_asker_after: u64,
    reset_at: i64,
) -> String {
    let own = settings.per_user_monthly_pictures;
    let limit = settings.monthly_pictures;
    let mut parts = Vec::new();
    if own > 0 {
        parts.push(format!(
            "{} of {own} left for this user",
            own.saturating_sub(by_asker_after)
        ));
    }
    if limit > 0 {
        parts.push(format!(
            "{} of {limit} left overall",
            limit.saturating_sub(drawn_after)
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(
            " Monthly allowance: {} (resets <t:{reset_at}:R>).",
            parts.join(", ")
        )
    }
}

/// Slugifies `prompt` into a clean Discord attachment filename, prefixing `SPOILER_` when
/// requested so Discord blurs the image until clicked.
fn output_filename(prompt: &str, format: &str, spoiler: bool) -> String {
    const MAX_SLUG_LEN: usize = 40;
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in prompt.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let base = if slug.is_empty() { "drawing" } else { slug };
    let ext = match format.trim().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => "jpeg",
        "webp" => "webp",
        _ => "png",
    };
    if spoiler {
        format!("SPOILER_{base}.{ext}")
    } else {
        format!("{base}.{ext}")
    }
}

/// The size for a shape the model asks for. Anything else is square.
fn size_for(shape: Option<&str>) -> &'static str {
    match shape {
        Some("landscape") => "1536x1024",
        Some("portrait") => "1024x1536",
        _ => "1024x1024",
    }
}

/// The still pictures in a message and in the message it replies to, in that order:
/// what "this picture" means to the asker. GIFs and videos are left out.
fn pictures_in(msg: &Message) -> Vec<media::Media> {
    let mut found = media::find_media(msg);
    if let Some(replied) = &msg.referenced_message {
        found.extend(media::find_media(replied));
    }
    found.retain(|media| media.kind == MediaKind::Image);
    found.truncate(MAX_PICTURES);
    found
}

/// [`pictures_in`], plus the rest of Vivy's answer when the message replies to one of hers:
/// a long answer is several messages, and older answers had their picture in a message of
/// its own, so "make it night" replying to the text should still find the picture. The answer's other messages are her messages
/// right next to the one replied to, up to [`NEIGHBOURS`] each way, until someone else's.
async fn pictures_around(ctx: &BotCtx, msg: &Message) -> Vec<media::Media> {
    let mut found = pictures_in(msg);
    if let Some(replied) = &msg.referenced_message
        && replied.author.id == ctx.bot_id
    {
        let before = Page::Before(replied.id);
        let after = Page::After(replied.id);
        // Discord lists newest first; walking away from the replied message means going
        // backwards through "before" and forwards through "after".
        let (before, mut after) =
            tokio::join!(neighbours(ctx, msg, before), neighbours(ctx, msg, after),);
        after.reverse();
        for message in own_run(ctx, before).chain(own_run(ctx, after)) {
            found.extend(
                media::find_media(&message)
                    .into_iter()
                    .filter(|media| media.kind == MediaKind::Image),
            );
        }
        found.truncate(MAX_PICTURES);
    }
    found
}

async fn neighbours(ctx: &BotCtx, msg: &Message, which: Page) -> Vec<Message> {
    match get_messages(&ctx.http, msg.channel_id, which, NEIGHBOURS).await {
        Ok(messages) => messages,
        Err(err) => {
            warn!("couldn't read the messages around an answer: {err:#}");
            Vec::new()
        }
    }
}

/// The bot's own messages at the start of `messages`, stopping at the first from anyone else.
fn own_run(ctx: &BotCtx, messages: Vec<Message>) -> impl Iterator<Item = Message> {
    let bot = ctx.bot_id;
    messages
        .into_iter()
        .take_while(move |message| message.author.id == bot)
}

/// Where a picture to draw from comes from, as the model names it in `pictures`.
#[derive(Debug, PartialEq)]
enum Source {
    /// The pictures in the asker's message and the one it replies to.
    Message,
    /// The still pictures of the message a Discord message link points to.
    Link(String),
    /// A custom emoji, by its ID (from its code, `<:name:id>`).
    Emoji(u64),
    /// A custom emoji of the asker's server, by its name (`:name:`).
    EmojiName(String),
    /// A picture's own link, like `https://example.com/cat.png`.
    Web(String),
    /// A file stored in the sandbox `/workspace`, written as `"workspace:<rel_path>"`.
    Workspace(String),
    /// Someone's profile picture: a mention, user ID, name or "me".
    Profile(String),
}

/// Normalizes and validates a `save_to_workspace` path for generated images before billing.
fn normalize_workspace_image_path(raw: &str, format: &str) -> Result<String> {
    let clean = crate::util::sandbox::sanitize_rel_path(raw)
        .map_err(|err| user_error(format!("invalid `save_to_workspace` path `{raw}`: {err}")))?
        .to_string_lossy()
        .into_owned();
    let ext = match format {
        "jpeg" | "jpg" => "jpg",
        "webp" => "webp",
        _ => "png",
    };
    let lower = clean.to_ascii_lowercase();
    let with_ext = if lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
    {
        clean
    } else {
        format!("{clean}.{ext}")
    };
    Ok(crate::util::sandbox::sanitize_rel_path(&with_ext)
        .map_err(|err| {
            user_error(format!(
                "invalid `save_to_workspace` path `{with_ext}`: {err}"
            ))
        })?
        .to_string_lossy()
        .into_owned())
}

/// The sources in `pictures`, in order, each once. Which kind each is comes from how it's
/// written: a message link, an emoji code, a web link, `workspace:<path>`; anything else is a person.
fn sources(args: &Value) -> Vec<Source> {
    let mut sources = Vec::new();
    let names = args["pictures"].as_array().into_iter().flatten();
    for name in names.filter_map(Value::as_str).map(str::trim) {
        let source = if name.is_empty() {
            continue;
        } else if name.eq_ignore_ascii_case(FROM_MESSAGE) {
            Source::Message
        } else if let Some(rel) = name
            .strip_prefix("workspace:")
            .or_else(|| name.strip_prefix("WORKSPACE:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Source::Workspace(rel.to_string())
        } else if parse_link(name).is_some() {
            Source::Link(name.to_string())
        } else if let Some(id) = emoji_id(name) {
            Source::Emoji(id)
        } else if let Some(emoji) = emoji_name(name) {
            Source::EmojiName(emoji.to_string())
        } else if let Some(link) = web_link(name) {
            Source::Web(link.to_string())
        } else {
            Source::Profile(name.to_string())
        };
        if !sources.contains(&source) {
            sources.push(source);
        }
    }
    sources
}

/// The ID in a custom emoji's code: `<:name:id>`, or `<a:name:id>` for an animated one.
fn emoji_id(text: &str) -> Option<u64> {
    let inner = text.strip_prefix('<')?.strip_suffix('>')?;
    let inner = inner
        .strip_prefix("a:")
        .or_else(|| inner.strip_prefix(':'))?;
    let (name, id) = inner.split_once(':')?;
    if name.is_empty() {
        return None;
    }
    // Discord IDs are never 0, and twilight panics on an ID of 0.
    id.parse().ok().filter(|id| *id != 0)
}

/// The name in `:name:`, how people write a server's emoji without its code. Emoji names
/// are 2 to 32 letters, digits and underscores.
fn emoji_name(text: &str) -> Option<&str> {
    let name = text.strip_prefix(':')?.strip_suffix(':')?;
    let valid = (2..=32).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some(name)
}

/// A web link (http or https), without the `<>` Discord lets people put around one.
fn web_link(text: &str) -> Option<&str> {
    let link = text.trim_start_matches('<').trim_end_matches('>');
    let lower = link.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then_some(link)
}

/// Where a custom emoji's picture is. A PNG is a still, even of an animated emoji (its
/// first frame).
fn emoji_url(id: u64) -> String {
    format!("https://cdn.discordapp.com/emojis/{id}.png?size={EMOJI_SIZE}")
}

/// The ID of the asker's server's emoji called `name` (any case), from the cache.
fn server_emoji(ctx: &BotCtx, asker: &Asker, name: &str) -> Option<u64> {
    let ids = ctx.cache.guild_emojis(asker.guild?)?;
    let found = ids
        .iter()
        .filter_map(|&id| ctx.cache.emoji(id))
        .find(|emoji| emoji.name().eq_ignore_ascii_case(name))?;
    Some(found.id().get())
}

/// Downloads up to `MAX_PICTURES` still media entries concurrently while preserving original
/// order; failed individual downloads are logged and skipped.
async fn load_media_images(found: Vec<media::Media>) -> Vec<ModelImage> {
    let items: Vec<media::Media> = found.into_iter().take(MAX_PICTURES).collect();
    if items.is_empty() {
        return Vec::new();
    }
    let mut slots: Vec<Option<Vec<ModelImage>>> =
        std::iter::repeat_with(|| None).take(items.len()).collect();
    let mut downloads = stream::iter(items.into_iter().enumerate().map(|(idx, item)| async move {
        let res = media::load_for_model(&item).await;
        (idx, res)
    }))
    .buffer_unordered(4);
    while let Some((idx, res)) = downloads.next().await {
        match res {
            Ok(loaded) => slots[idx] = Some(loaded),
            Err(err) => warn!("couldn't download a picture to draw from: {err:#}"),
        }
    }
    let mut pictures = Vec::new();
    for loaded in slots.into_iter().flatten() {
        if pictures.len() >= MAX_PICTURES {
            break;
        }
        pictures.extend(loaded);
    }
    pictures.truncate(MAX_PICTURES);
    pictures
}

/// The still pictures in `msg` itself (not GIFs or videos), downloaded. Ones that fail are
/// left out and logged.
async fn still_pictures(msg: &Message) -> Vec<ModelImage> {
    let found: Vec<media::Media> = media::find_media(msg)
        .into_iter()
        .filter(|media| media.kind == MediaKind::Image)
        .take(MAX_PICTURES)
        .collect();
    load_media_images(found).await
}

/// The picture at `url` (a web link or an emoji's), downloaded safely. A failure is told to
/// the model with why: not a picture, too big, a private address, not found...
async fn picture_at(url: &str) -> Result<Vec<ModelImage>> {
    match media::load_still(url).await {
        Ok(picture) => Ok(vec![picture]),
        Err(err) => {
            warn!(url, "couldn't load a picture to draw from: {err:#}");
            Err(user_error(format!(
                "I couldn't use the picture at {url}: {err:#}. Leave it out of `pictures`, or try another link."
            )))
        }
    }
}

/// Executes reference source loaders concurrently (bounded to 4 at once), preserving exact
/// source order, propagating the first error in source order (stopping once `max_pictures`
/// images are collected), and truncating to `max_pictures`.
async fn load_sources_ordered<F>(loaders: Vec<F>, max_pictures: usize) -> Result<Vec<ModelImage>>
where
    F: std::future::Future<Output = Result<Vec<ModelImage>>>,
{
    if loaders.is_empty() || max_pictures == 0 {
        return Ok(Vec::new());
    }
    let mut slots: Vec<Option<Result<Vec<ModelImage>>>> = std::iter::repeat_with(|| None)
        .take(loaders.len())
        .collect();
    let mut downloads = stream::iter(
        loaders
            .into_iter()
            .enumerate()
            .map(|(idx, fut)| async move { (idx, fut.await) }),
    )
    .buffer_unordered(4);
    while let Some((idx, res)) = downloads.next().await {
        slots[idx] = Some(res);
    }
    let mut pictures = Vec::new();
    for slot in slots {
        if pictures.len() >= max_pictures {
            break;
        }
        pictures.extend(slot.expect("all source slots populated")?);
    }
    pictures.truncate(max_pictures);
    Ok(pictures)
}

/// Downloads the pictures `source` names. Errors are for the model: a person it can't find,
/// a message without pictures, a link she may not open or can't download.
async fn load_pictures(ctx: &BotCtx, asker: &Asker, source: &Source) -> Result<Vec<ModelImage>> {
    match source {
        Source::Profile(who) => {
            let lookup = Lookup {
                bot: ctx.bot_id,
                guild: asker.guild,
                asker: asker.user,
            };
            let picture =
                profile_picture_cached(&ctx.cache, &ctx.http, &lookup, Some(who), PROFILE_SIZE)
                    .await?;
            Ok(vec![picture.image])
        }
        Source::Message => {
            let msg = get_message(&ctx.http, asker.channel, asker.message)
                .await
                .context("reading the asker's message")?;
            let found = pictures_around(ctx, &msg).await;
            let pictures = load_media_images(found).await;
            if pictures.is_empty() {
                return Err(user_error(
                    "there are no pictures in the asker's message or the one it replies to. Leave \"message\" out of `pictures`, or ask for the picture.",
                ));
            }
            Ok(pictures)
        }
        Source::Link(link) => {
            // The same rule as chat's `get_message`: this server or this DM only.
            let msg = linked_message(ctx, asker, link).await?;
            let pictures = still_pictures(&msg).await;
            if pictures.is_empty() {
                return Err(user_error(format!(
                    "the message at {link} has no still pictures I could load (GIFs and videos aren't used). Leave it out of `pictures`."
                )));
            }
            Ok(pictures)
        }
        Source::Emoji(id) => picture_at(&emoji_url(*id)).await,
        Source::EmojiName(name) => {
            let id = server_emoji(ctx, asker, name).ok_or_else(|| {
                user_error(format!(
                    "this server has no emoji called :{name}:. Use the emoji's code (<:name:id>) instead."
                ))
            })?;
            picture_at(&emoji_url(id)).await
        }
        Source::Web(url) => picture_at(url).await,
        Source::Workspace(rel) => {
            if !ctx
                .allows_async("sandbox", asker.guild, asker.channel)
                .await
            {
                return Err(user_error(
                    "reading `workspace:` images isn't allowed here because the sandbox feature is disabled in this channel.",
                ));
            }
            let clean = crate::util::sandbox::sanitize_rel_path(rel)
                .map_err(|err| user_error(format!("invalid workspace image path `{rel}`: {err}")))?
                .to_string_lossy()
                .into_owned();
            let ws_id = crate::util::sandbox::workspace_id_for(
                asker.guild.map(|g| g.get()),
                asker.user.get(),
            );
            let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
            let bytes = client
                .read_workspace_bytes(&ws_id, &clean, 20 * 1024 * 1024)
                .await
                .map_err(|err| {
                    user_error(format!("couldn't read `/workspace/{clean}`: {err:#}"))
                })?;
            let img = media::decode_or_convert_image(bytes).await.map_err(|err| {
                user_error(format!(
                    "`/workspace/{clean}` isn't a supported image: {err:#}"
                ))
            })?;
            Ok(vec![img])
        }
    }
}

/// Tracks pictures currently being drawn so concurrent calls cannot race past
/// `monthly_pictures` or `per_user_monthly_pictures` while OpenAI is drawing.
#[derive(Default)]
struct InFlight {
    total: u64,
    by_user: HashMap<u64, u64>,
}

#[derive(Default)]
struct Reservations {
    gate: tokio::sync::Mutex<()>,
    in_flight: Arc<Mutex<InFlight>>,
}

/// Releases one reserved picture slot when a call finishes, fails, or is cancelled.
struct Reservation {
    in_flight: Arc<Mutex<InFlight>>,
    user: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        in_flight.total = in_flight.total.saturating_sub(1);
        if let Some(count) = in_flight.by_user.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                in_flight.by_user.remove(&self.user);
            }
        }
    }
}

impl Reservations {
    /// Checks both monthly limits including in-flight drawings and reserves one slot for
    /// `user` until the returned guard is dropped.
    fn try_reserve(
        &self,
        settings: &Settings,
        drawn: u64,
        by_asker: u64,
        user: u64,
        reset_at: i64,
    ) -> Result<Reservation> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = drawn.saturating_add(in_flight.total);
        let user_total =
            by_asker.saturating_add(in_flight.by_user.get(&user).copied().unwrap_or(0));
        if let Some(refusal) = over_limit(settings, total, user_total, reset_at) {
            return Err(user_error(refusal));
        }
        in_flight.total = in_flight.total.saturating_add(1);
        *in_flight.by_user.entry(user).or_insert(0) += 1;
        Ok(Reservation {
            in_flight: Arc::clone(&self.in_flight),
            user,
        })
    }
}

#[derive(Default)]
pub struct Drawing {
    reservations: Reservations,
}

#[async_trait]
impl Feature for Drawing {
    fn name(&self) -> &'static str {
        "drawing"
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        if !has_key() {
            return Vec::new();
        }
        vec![ToolDef {
            name: TOOL,
            description: "Generate or edit a real image and attach it to your reply (or save straight to `/workspace` via `save_to_workspace` for `sandbox_run`/video/PDF/web pages). \
Write `prompt` in English describing subject, action, style, colors, lighting, framing, and any in-image text in quotes. \
To edit or combine reference images, pass them in `pictures` (first = base) and state what to do with each in `prompt`. You can also call `look_at_profile_picture` first and describe someone in `prompt`.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "What to draw, or how to edit/combine `pictures`."},
                    "shape": {"type": "string", "enum": ["square", "landscape", "portrait"], "description": "Default: square."},
                    "pictures": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Reference images in order (<=4; first = base). Each: \"message\" (asker's + replied-to message), \"workspace:<rel_path>\" (file under sandbox `/workspace`), user mention/ID/name or \"me\" (avatar), Discord message link, custom emoji `<:name:id>`, or https image URL. Omit for new image."
                    },
                    "save_to_workspace": {
                        "type": "string",
                        "description": "Optional relative path under `/workspace` (e.g. `\"art/hero.png\"`) to save the generated image for `sandbox_run` or `antigravity_task`. When set, `attach` defaults to false so intermediate assets don't spam Discord."
                    },
                    "attach": {
                        "type": "boolean",
                        "description": "Whether to attach the image to your Discord reply (defaults to true, or false when `save_to_workspace` is set)."
                    },
                    "spoiler": {
                        "type": "boolean",
                        "description": "Blur as Discord spoiler (default false)."
                    }
                },
                "required": ["prompt"]
            }),
        }]
    }

    fn tool_status(&self, _tool: &str, _args: &Value) -> Option<&'static str> {
        Some("🎨 Drawing, this can take a minute…")
    }

    fn dynamic_tool_status(&self, _tool: &str, args: &Value) -> Option<String> {
        if !sources(args).is_empty() {
            return Some("🎨 Editing picture…".to_string());
        }
        let shape = match args.get("shape").and_then(Value::as_str) {
            Some("landscape") => "landscape",
            Some("portrait") => "portrait",
            _ => "square",
        };
        Some(format!("🎨 Drawing ({shape})…"))
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        _name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        let images = ctx
            .ai
            .images
            .as_ref()
            .ok_or_else(|| user_error("drawing isn't set up (no OPENAI_TOKEN)"))?;
        let settings: Settings = ctx.config.feature("drawing")?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| user_error("give a prompt: what to draw"))?
            .to_string();
        let handed_back = args.get("post").and_then(Value::as_bool) == Some(false);
        let save_workspace_path = match args
            .get("save_to_workspace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                if !ctx
                    .allows_async("sandbox", asker.guild, asker.channel)
                    .await
                {
                    return Err(user_error(
                        "saving generated images to `/workspace` isn't allowed here because the sandbox feature is disabled in this channel.",
                    ));
                }
                let normalized = normalize_workspace_image_path(raw, &settings.format)?;
                let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
                if !client.is_configured_and_present() {
                    return Err(user_error(
                        "saving generated images to `/workspace` isn't available right now because the sandbox daemon socket isn't present.",
                    ));
                }
                client.health().await.map_err(|err| {
                    user_error(format!(
                        "saving generated images to `/workspace` isn't available right now because the sandbox daemon isn't reachable: {err:#}"
                    ))
                })?;
                Some(normalized)
            }
            None => None,
        };
        let attach = args
            .get("attach")
            .and_then(Value::as_bool)
            .unwrap_or(save_workspace_path.is_none());
        if !attach && !handed_back && save_workspace_path.is_none() {
            return Err(user_error(
                "`attach` cannot be `false` unless `save_to_workspace` is set — otherwise the drawn image would be discarded.",
            ));
        }

        let now = Utc::now();
        let since = month_start(now);
        let reset_at = next_month_start(now);
        let user = asker.user.get();
        let ((drawn, _), by_asker, reservation) = {
            let _gate = self.reservations.gate.lock().await;
            let ((drawn, usd), by_asker) = ctx
                .db
                .read(move |conn| {
                    Ok((
                        store::drawn_since(conn, since)?,
                        store::drawn_for_since(conn, user, since)?,
                    ))
                })
                .await?;
            let reservation = self
                .reservations
                .try_reserve(&settings, drawn, by_asker, user, reset_at)?;
            ((drawn, usd), by_asker, reservation)
        };

        let ref_sources: Vec<Source> = sources(args).into_iter().take(MAX_PICTURES).collect();
        let pictures = load_sources_ordered(
            ref_sources
                .iter()
                .map(|source| load_pictures(ctx, asker, source))
                .collect(),
            MAX_PICTURES,
        )
        .await?;

        let shape = args.get("shape").and_then(Value::as_str);
        let model = match pictures.is_empty() {
            true => &settings.model,
            false => &settings.edit_model,
        };
        let request = PictureRequest {
            model,
            prompt: &prompt,
            pictures: &pictures,
            size: size_for(shape),
            quality: quality(&settings, args),
            format: &settings.format,
            moderation: moderation(&settings, args),
            job: job(args),
        };
        let picture = images.draw(&request).await?;
        info!(channel = %asker.channel, model, usd = picture.usd, "drew a picture");

        // Record the drawn picture and release the in-flight reservation immediately after
        // billing succeeds, before attempting any optional workspace write, so a sandbox
        // write error can never bypass monthly limits.
        let drawn_record = store::Drawn {
            message_id: snowflake_at(Utc::now()) + fastrand::u64(..1 << 22),
            guild_id: asker.guild.map(|g| g.get()),
            channel_id: asker.channel.get(),
            user_id: asker.user.get(),
            prompt: prompt.clone(),
            usd: picture.usd,
            at: Utc::now().timestamp(),
        };
        {
            let _gate = self.reservations.gate.lock().await;
            ctx.db
                .call(move |conn| Ok(store::record(conn, &drawn_record)?))
                .await?;
            drop(reservation);
        }

        let spoiler = args
            .get("spoiler")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allowance = remaining_allowance_note(
            &settings,
            drawn.saturating_add(1),
            by_asker.saturating_add(1),
            reset_at,
        );
        let mut saved_ws_note: Option<String> = None;
        if let Some(rel) = save_workspace_path.as_deref() {
            let ws_id = crate::util::sandbox::workspace_id_for(
                asker.guild.map(|g| g.get()),
                asker.user.get(),
            );
            let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
            client
                .write_workspace_file(&ws_id, rel, &picture.data)
                .await
                .map_err(|err| {
                    user_error(format!(
                        "drew the picture, but couldn't save it to `/workspace/{rel}`: {err:#}"
                    ))
                })?;
            saved_ws_note = Some(format!("/workspace/{rel}"));
        }

        let reply = if handed_back {
            let mime = match picture.format.as_str() {
                "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                _ => "image/png",
            };
            ToolReply {
                text: format!("The picture is drawn and handed back, not posted.{allowance}"),
                images: vec![ModelImage::new(mime, picture.data)],
                files: Vec::new(),
                opened: Vec::new(),
            }
        } else if !attach {
            let saved = saved_ws_note.as_deref().unwrap_or("/workspace");
            ToolReply {
                text: format!(
                    "Saved the generated image to `{saved}` ({:.1} KiB) without posting to Discord; pass it to `sandbox_run` or `antigravity_task` (`workspace_files`).{allowance}",
                    picture.data.len() as f64 / 1024.0
                ),
                images: Vec::new(),
                files: Vec::new(),
                opened: Vec::new(),
            }
        } else {
            let filename = output_filename(&prompt, &picture.format, spoiler);
            let ws_extra = saved_ws_note
                .as_deref()
                .map(|p| format!(" Also saved to `{p}`."))
                .unwrap_or_default();
            ToolReply {
                text: format!(
                    "The picture is drawn and goes out attached to your answer.{ws_extra} It is your answer: write at most a short line with it, and don't describe it.{allowance}"
                ),
                images: Vec::new(),
                files: vec![ReplyFile {
                    name: filename,
                    data: picture.data,
                    note: format!("[Picture you drew] {prompt}"),
                }],
                opened: Vec::new(),
            }
        };

        Ok(reply)
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        if !has_key() {
            return Ok(Vec::new());
        }
        let settings: Settings = ctx.config.feature("drawing")?;
        let since = month_start(Utc::now());
        let (drawn, usd) = ctx
            .db
            .read(move |conn| Ok(store::drawn_since(conn, since)?))
            .await?;
        let pictures = match settings.monthly_pictures {
            0 => drawn.to_string(),
            limit => format!("{drawn} / {limit}"),
        };
        Ok(vec![
            Stat::new("Drawn this month", pictures),
            Stat::new("Cost", format!("${usd:.2}")),
        ])
    }
}

/// The spend job a picture is counted under: "drawing", unless a game asked for its own.
fn job(args: &Value) -> &'static str {
    match args.get("job").and_then(Value::as_str) {
        Some("game_art") => "game_art",
        _ => "drawing",
    }
}

/// OpenAI's safety filter for a picture: the setting, except that games ask for the less
/// strict one, since their host chose a game with deaths in it.
fn moderation<'a>(settings: &'a Settings, args: &Value) -> &'a str {
    match job(args) {
        "game_art" => "low",
        _ => &settings.moderation,
    }
}

/// How good a picture is: the setting, except that games pick their own: `quality` in the
/// arguments, or else high (their maps are full of small sprites).
fn quality<'a>(settings: &'a Settings, args: &Value) -> &'a str {
    match job(args) {
        "game_art" => match args.get("quality").and_then(Value::as_str) {
            Some("low") => "low",
            Some("medium") => "medium",
            Some("xhigh") => "xhigh",
            Some("max") => "max",
            _ => "high",
        },
        _ => &settings.quality,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::discord::test_message;
    use twilight_model::channel::Attachment;

    fn attachment(url: &str, content_type: &str) -> Attachment {
        serde_json::from_value(json!({
            "id": "1", "filename": "a", "size": 1, "url": url, "proxy_url": url,
            "content_type": content_type,
        }))
        .unwrap()
    }

    fn message(attachments: Vec<Attachment>) -> Message {
        let mut msg = test_message(json!({}));
        msg.attachments = attachments;
        msg
    }

    #[test]
    fn games_count_their_pictures_apart() {
        assert_eq!(job(&json!({"job": "game_art"})), "game_art");
        assert_eq!(job(&json!({"job": "chat"})), "drawing");
        assert_eq!(job(&json!({})), "drawing");
    }

    #[test]
    fn games_use_the_less_strict_filter() {
        let settings = Settings::default();
        assert_eq!(moderation(&settings, &json!({"job": "game_art"})), "low");
        assert_eq!(moderation(&settings, &json!({})), "auto");
        assert_eq!(quality(&settings, &json!({"job": "game_art"})), "high");
        let medium = json!({"job": "game_art", "quality": "medium"});
        assert_eq!(quality(&settings, &medium), "medium");
        assert_eq!(quality(&settings, &json!({"quality": "low"})), "medium");
        assert_eq!(quality(&settings, &json!({})), "medium");
    }

    #[test]
    fn finds_the_pictures_to_draw_from() {
        let mut msg = message(vec![
            attachment("https://cdn/a.png", "image/png"),
            attachment("https://cdn/b.gif", "image/gif"),
        ]);
        msg.referenced_message = Some(Box::new(message(vec![attachment(
            "https://cdn/c.webp",
            "image/webp",
        )])));
        let urls: Vec<String> = pictures_in(&msg).into_iter().map(|m| m.url).collect();
        assert_eq!(urls, ["https://cdn/a.png", "https://cdn/c.webp"]);
        assert!(pictures_in(&message(Vec::new())).is_empty());
    }

    #[test]
    fn reads_which_pictures_to_draw_from() {
        let args = json!({"pictures": ["<@123>", "Message", "me", "<@123>", " "]});
        assert_eq!(
            sources(&args),
            [
                Source::Profile("<@123>".into()),
                Source::Message,
                Source::Profile("me".into()),
            ]
        );
        assert!(sources(&json!({})).is_empty());
        assert!(sources(&json!({"pictures": "message"})).is_empty());
    }

    #[test]
    fn tells_links_and_emoji_from_people() {
        let args = json!({"pictures": [
            "https://discord.com/channels/1/2/3",
            "<a:dance:456>",
            "<:pog:123>",
            ":pog:",
            "<https://example.com/cat.png>",
            "https://cdn.discordapp.com/attachments/1/2/x.png",
            "Cherry",
            ":)",
            "<@123>",
        ]});
        assert_eq!(
            sources(&args),
            [
                Source::Link("https://discord.com/channels/1/2/3".into()),
                Source::Emoji(456),
                Source::Emoji(123),
                Source::EmojiName("pog".into()),
                Source::Web("https://example.com/cat.png".into()),
                Source::Web("https://cdn.discordapp.com/attachments/1/2/x.png".into()),
                Source::Profile("Cherry".into()),
                Source::Profile(":)".into()),
                Source::Profile("<@123>".into()),
            ]
        );
    }

    #[test]
    fn reads_emoji_codes() {
        assert_eq!(emoji_id("<:pog:123>"), Some(123));
        assert_eq!(emoji_id("<a:dance:456>"), Some(456));
        assert_eq!(emoji_id("<:a:7>"), Some(7));
        assert_eq!(emoji_id("<:pog:0>"), None);
        assert_eq!(emoji_id("<::123>"), None);
        assert_eq!(emoji_id("pog:123"), None);
        assert_eq!(emoji_id("<@123>"), None);
        assert_eq!(emoji_name(":big_cat2:"), Some("big_cat2"));
        assert_eq!(emoji_name(":a:"), None);
        assert_eq!(emoji_name(":two words:"), None);
        assert_eq!(
            emoji_url(456),
            "https://cdn.discordapp.com/emojis/456.png?size=512"
        );
    }

    #[test]
    fn limits_for_everyone_and_each_person() {
        let settings = Settings::default();
        let reset = 1_796_083_200;
        assert_eq!(over_limit(&settings, 0, 0, reset), None);
        assert_eq!(over_limit(&settings, 99, 19, reset), None);
        let global_msg = over_limit(&settings, 100, 0, reset).unwrap();
        assert!(global_msg.contains("used up"));
        assert!(global_msg.contains("<t:1796083200:R>"));
        let user_msg = over_limit(&settings, 50, 20, reset).unwrap();
        assert!(user_msg.contains("for this month"));
        assert!(user_msg.contains("<t:1796083200:R>"));
        // 0 turns a limit off.
        let open = Settings {
            monthly_pictures: 0,
            per_user_monthly_pictures: 0,
            ..Settings::default()
        };
        assert_eq!(over_limit(&open, 1000, 1000, reset), None);
    }

    #[test]
    fn shapes_and_defaults() {
        assert_eq!(size_for(Some("landscape")), "1536x1024");
        assert_eq!(size_for(Some("portrait")), "1024x1536");
        assert_eq!(size_for(Some("round")), "1024x1024");
        assert_eq!(size_for(None), "1024x1024");
        let settings = Settings::default();
        assert_eq!(settings.model, "gpt-image-2.6-flare");
        assert_eq!(settings.edit_model, "gpt-image-2.6-sunburst");
    }

    #[test]
    fn reservations_enforce_monthly_and_per_user_limits() {
        let settings = Settings {
            monthly_pictures: 3,
            per_user_monthly_pictures: 2,
            ..Settings::default()
        };
        let reservations = Reservations::default();
        let reset = 1_796_083_200;

        // User 1 reserves two slots concurrently (reaches per-user limit of 2).
        let u1_a = reservations.try_reserve(&settings, 0, 0, 1, reset).unwrap();
        let u1_b = reservations.try_reserve(&settings, 0, 0, 1, reset).unwrap();
        let err = reservations
            .try_reserve(&settings, 0, 0, 1, reset)
            .err()
            .unwrap();
        assert!(err.to_string().contains("for this month"));

        // User 2 can still take the 3rd overall slot, then the monthly cap blocks everyone.
        let u2_a = reservations.try_reserve(&settings, 0, 0, 2, reset).unwrap();
        let err = reservations
            .try_reserve(&settings, 0, 0, 3, reset)
            .err()
            .unwrap();
        assert!(err.to_string().contains("used up"));

        // Dropping a guard (error or cancellation) releases both total and per-user counts.
        drop(u1_a);
        let u1_c = reservations.try_reserve(&settings, 0, 0, 1, reset).unwrap();
        drop(u1_b);
        drop(u1_c);
        drop(u2_a);

        let state = reservations.in_flight.lock().unwrap();
        assert_eq!(state.total, 0);
        assert!(state.by_user.is_empty());
    }

    #[test]
    fn slugifies_output_filename_with_optional_spoiler_prefix() {
        assert_eq!(
            output_filename("A cozy rainy cafe, pixel art!", "png", false),
            "a-cozy-rainy-cafe-pixel-art.png"
        );
        assert_eq!(
            output_filename("Boss fight reveal!!", "webp", true),
            "SPOILER_boss-fight-reveal.webp"
        );
        assert_eq!(output_filename("日本語だけ", "png", false), "drawing.png");
        assert_eq!(
            output_filename("日本語だけ", "jpeg", true),
            "SPOILER_drawing.jpeg"
        );
    }

    #[test]
    fn dynamic_status_and_allowance_note_and_next_month_rollover() {
        let d = Drawing::default();
        assert_eq!(
            d.dynamic_tool_status(TOOL, &json!({"prompt": "cat"})),
            Some("🎨 Drawing (square)…".to_string())
        );
        assert_eq!(
            d.dynamic_tool_status(TOOL, &json!({"prompt": "cat", "shape": "landscape"})),
            Some("🎨 Drawing (landscape)…".to_string())
        );
        assert_eq!(
            d.dynamic_tool_status(TOOL, &json!({"prompt": "hat", "pictures": ["message"]})),
            Some("🎨 Editing picture…".to_string())
        );

        let dec = DateTime::parse_from_rfc3339("2026-12-14T21:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let jan = DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(next_month_start(dec), jan);

        let note = remaining_allowance_note(&Settings::default(), 10, 3, jan);
        assert!(note.contains("17 of 20 left for this user"), "{note}");
        assert!(note.contains("90 of 100 left overall"), "{note}");
        assert!(note.contains(&format!("<t:{jan}:R>")), "{note}");
    }

    #[tokio::test]
    async fn serialized_reservations_prevent_overspend_and_double_count_races() {
        use tokio::sync::Barrier;

        let db = crate::core::db::Db::open_in_memory().await.unwrap();
        db.call(|conn| {
            crate::core::db::migrate(conn, "drawing", store::MIGRATIONS)?;
            Ok(())
        })
        .await
        .unwrap();

        let reservations = Arc::new(Reservations::default());
        let barrier = Arc::new(Barrier::new(16));
        let since = 0i64;
        let reset_at = 2_000_000_000i64;

        let mut handles = Vec::new();
        for i in 0..16u64 {
            let db = db.clone();
            let res = Arc::clone(&reservations);
            let cfg = Settings {
                monthly_pictures: 5,
                per_user_monthly_pictures: 3,
                ..Settings::default()
            };
            let b = Arc::clone(&barrier);
            // 2 distinct users (each capped at 3) competing for global cap of 5.
            let user = if i < 8 { 101 } else { 202 };
            handles.push(tokio::spawn(async move {
                b.wait().await;
                let guard = {
                    let _gate = res.gate.lock().await;
                    let ((drawn, _), by_asker) = db
                        .call(move |conn| {
                            Ok((
                                store::drawn_since(conn, since)?,
                                store::drawn_for_since(conn, user, since)?,
                            ))
                        })
                        .await
                        .unwrap();
                    match res.try_reserve(&cfg, drawn, by_asker, user, reset_at) {
                        Ok(g) => g,
                        Err(_) => return false,
                    }
                };
                // Simulate external API latency outside the gate.
                tokio::time::sleep(std::time::Duration::from_millis((i % 3) * 5)).await;
                let row = store::Drawn {
                    message_id: 1000 + i,
                    guild_id: Some(1),
                    channel_id: 2,
                    user_id: user,
                    prompt: "cat".into(),
                    usd: 0.04,
                    at: 100 + i as i64,
                };
                {
                    let _gate = res.gate.lock().await;
                    db.call(move |conn| Ok(store::record(conn, &row)?))
                        .await
                        .unwrap();
                    drop(guard);
                }
                true
            }));
        }

        let mut succeeded = 0usize;
        for h in handles {
            if h.await.unwrap() {
                succeeded += 1;
            }
        }
        assert_eq!(
            succeeded, 5,
            "exact global monthly cap of 5 must be enforced"
        );
        let ((total, _), u1, u2) = db
            .call(move |conn| {
                Ok((
                    store::drawn_since(conn, since)?,
                    store::drawn_for_since(conn, 101, since)?,
                    store::drawn_for_since(conn, 202, since)?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(total, 5);
        assert!(
            u1 <= 3 && u2 <= 3,
            "per-user cap 3 violated: u1={u1}, u2={u2}"
        );
    }

    async fn drawing_test_ctx(config_toml: &str) -> BotCtx {
        use tokio::sync::broadcast;
        use tokio_util::sync::CancellationToken;
        use tokio_util::task::TaskTracker;
        use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};

        let db = crate::core::db::Db::open_in_memory().await.unwrap();
        db.call(|conn| {
            crate::core::db::migrate(conn, "drawing", store::MIGRATIONS)?;
            Ok(())
        })
        .await
        .unwrap();
        let config = Arc::new(crate::core::config::Config::parse(config_toml).unwrap());
        let http = Arc::new(
            crate::util::discord::Http::builder()
                .token("Bot test".to_string())
                .ratelimiter(None)
                .build(),
        );
        let cache = Arc::new(
            DefaultInMemoryCache::builder()
                .resource_types(ResourceType::empty())
                .build(),
        );
        let (events, _) = broadcast::channel(8);
        let images = crate::ai::Images::new(reqwest::Client::new(), "test-key".into(), None);
        BotCtx {
            http,
            cache,
            gateway: Arc::new(crate::core::gateway::Gateway::new(Vec::new())),
            application_id: crate::util::discord::ApplicationId::new(1),
            commands: Arc::new(Vec::new()),
            db,
            config,
            ai: crate::ai::Ai::new(None, None, Vec::new(), Vec::new(), Some(images), None),
            web: reqwest::Client::new(),
            events,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            timers: crate::core::Timers::default(),
            features: Arc::new(Vec::new()),
            bot_id: crate::util::discord::UserId::new(2),
            bot_name: "VivyTest".to_string(),
            app_owners: Arc::new(Vec::new()),
            started_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn attach_false_without_workspace_and_missing_sandbox_fail_before_db_or_api() {
        let ctx = drawing_test_ctx(
            r#"
[features.sandbox]
enabled = true
socket = "/tmp/vivy-nonexistent-sandbox-socket.sock"
"#,
        )
        .await;
        let asker = Asker {
            user: crate::util::discord::UserId::new(42),
            guild: Some(crate::util::discord::GuildId::new(10)),
            channel: crate::util::discord::ChannelId::new(20),
            message: crate::util::discord::MessageId::new(30),
            posted: Default::default(),
        };

        // 1. `attach: false` without `save_to_workspace` is rejected upfront with 0 DB reads.
        let err = Drawing::default()
            .run_tool_with_pictures(
                &ctx,
                &asker,
                TOOL,
                &json!({"prompt": "a lantern", "attach": false}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("attach"), "{err:#}");
        assert_eq!(ctx.db.stats_snapshot().reads, 0);

        // 2. `save_to_workspace` with unreachable/missing sandbox socket fails before quota check or billing.
        let ws_err = Drawing::default()
            .run_tool_with_pictures(
                &ctx,
                &asker,
                TOOL,
                &json!({"prompt": "a lantern", "save_to_workspace": "art/lantern.png"}),
            )
            .await
            .unwrap_err();
        assert!(
            ws_err.to_string().to_lowercase().contains("sandbox"),
            "{ws_err:#}"
        );
        assert_eq!(ctx.db.stats_snapshot().reads, 0);
    }

    #[tokio::test]
    async fn load_sources_ordered_runs_concurrently_and_preserves_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let delays_ms = [30u64, 15, 5];
        let loaders: Vec<_> = delays_ms
            .iter()
            .enumerate()
            .map(|(idx, &ms)| {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(vec![ModelImage::new("image/png", vec![idx as u8; 4])])
                }
            })
            .collect();

        let images = load_sources_ordered(loaders, MAX_PICTURES).await.unwrap();
        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "expected concurrent reference image downloads"
        );
        assert_eq!(images.len(), 3);
        assert_eq!(&*images[0].data, &[0, 0, 0, 0]);
        assert_eq!(&*images[1].data, &[1, 1, 1, 1]);
        assert_eq!(&*images[2].data, &[2, 2, 2, 2]);
    }
}
