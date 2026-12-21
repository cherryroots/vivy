//! Music: Vivy composes and iteratively edits songs with Google's Lyria 4.
//!
//! Chat gets two deferred tools:
//! - `generate_music`: compose a new 48 kHz stereo song (~45s–5min) or iteratively edit a
//!   prior track (inpainting, extending, prepending, inserting sections, single-stem edits,
//!   lyric edits/translations, covers, or instrumental audio references). The generated MP3
//!   (or WAV) attaches to her reply via [`ToolReply::files`], and its `#id`, `track_id`,
//!   `filename`, and full Song Plan / lyrics are saved in SQLite.
//! - `list_music_tracks`: zero-cost SQLite lookup for recent tracks in the current channel
//!   (their `#id`, `track_id`, parent lineage, and full saved Song Plan / timestamps) so Vivy
//!   can target exact sections/timestamps or branch from earlier turns.
//!
//! Needs `GEMINI_API_KEY` in `.env` (paid tier for `lyria-4`), whichever provider chats.
//! Without it the tools aren't offered.

pub mod store;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use chrono::{DateTime, Datelike as _, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{AudioReference, MusicRequest, ReplyFile, ToolConcurrency, ToolDef, ToolReply};
use crate::core::{
    Asker, BotCtx, ComponentInteraction, DashboardCtx, DashboardGroup, DashboardSummary,
    DashboardTab, Feature, Respond as _, Result, Stat, user_error,
};
use crate::util::discord::{
    Draft, Message, Page, VIVY_TEAL, button, buttons, dashboard_back_button, emoji, get_message,
    get_messages, menu, menu_option, menu_row, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::media;
use crate::util::message_links::{linked_message, parse_link};
use crate::util::{count, env_key, month_start, shorten};
use twilight_model::channel::message::component::ButtonStyle;

const GENERATE_TOOL: &str = "generate_music";
const LIST_TOOL: &str = "list_music_tracks";
/// In `reference_audio`: audio attached to the asker's message or the one it replies to.
const FROM_MESSAGE: &str = "message";
/// In `previous_track_id` / `track_id`: resolve to the replied-to Vivy track or else channel latest.
const LATEST_TRACK: &str = "latest";
/// In `previous_track_id` / `track_id`: resolve strictly to the Vivy track being replied to.
const REPLIED_TRACK: &str = "replied";
/// How many of Vivy's neighbouring messages to inspect when replying to a multi-message answer.
const NEIGHBOURS: u16 = 4;
/// Maximum reference audio download size (50 MiB: inline base64 up to 10 MiB, Files API above).
const MAX_REFERENCE_AUDIO_BYTES: usize = 50 * 1024 * 1024;
/// Maximum Song Plan / lyrics characters returned inline in `generate_music` tool output.
const MAX_LYRICS_CHARS: usize = 4000;
/// Maximum Song Plan / lyrics characters returned by `list_music_tracks` when inspecting one track.
const MAX_INSPECT_LYRICS_CHARS: usize = 6000;

/// `[features.music]` settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Lyria model ID. Defaults to `"lyria-4"` (48 kHz stereo, ~45s–5min, multi-turn edits,
    /// instrumental audio references, $0.10/request on paid tier).
    pub model: String,
    /// Default output format: `"mp3"` (48 kHz 192 kbps, best for Discord) or `"wav"` (PCM).
    pub format: String,
    /// Most songs a month across all servers (0 for no limit).
    pub monthly_songs: u64,
    /// Most songs a month per user (0 for no limit per person).
    pub per_user_monthly_songs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            model: "lyria-4".to_string(),
            format: "mp3".to_string(),
            monthly_songs: 100,
            per_user_monthly_songs: 20,
        }
    }
}

/// Whether `GEMINI_API_KEY` is set, which Lyria needs.
fn has_key() -> bool {
    env_key("GEMINI_API_KEY").is_some()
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

/// Why no song can be generated right now (monthly global or per-user limit reached).
fn over_limit(settings: &Settings, generated: u64, by_asker: u64, reset_at: i64) -> Option<String> {
    let limit = settings.monthly_songs;
    if limit > 0 && generated >= limit {
        return Some(format!(
            "the month's music generations are used up ({generated} of {limit}, all servers together; 0 remaining, resets <t:{reset_at}:R>). Tell the asker plainly."
        ));
    }
    let own = settings.per_user_monthly_songs;
    if own > 0 && by_asker >= own {
        let global_left = if limit > 0 {
            format!(
                ", {} of {limit} overall remaining",
                limit.saturating_sub(generated)
            )
        } else {
            String::new()
        };
        return Some(format!(
            "the asker has had their {own} songs for this month ({by_asker} of {own} generated, 0 remaining{global_left}; resets <t:{reset_at}:R>). Tell them plainly."
        ));
    }
    None
}

/// Compact allowance summary appended to tool output after generating a song.
fn remaining_allowance_note(
    settings: &Settings,
    generated_after: u64,
    by_asker_after: u64,
    reset_at: i64,
) -> String {
    let own = settings.per_user_monthly_songs;
    let limit = settings.monthly_songs;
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
            limit.saturating_sub(generated_after)
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" Quota: {} (resets <t:{reset_at}:R>).", parts.join(", "))
    }
}

/// Slugifies `title_or_prompt` into a clean Discord attachment filename, prefixing `SPOILER_`
/// when requested.
fn output_filename(title_or_prompt: &str, format: &str, spoiler: bool) -> String {
    const MAX_SLUG_LEN: usize = 40;
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title_or_prompt.chars() {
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
    let base = if slug.is_empty() { "track" } else { slug };
    let ext = match format.trim().to_ascii_lowercase().as_str() {
        "wav" => "wav",
        _ => "mp3",
    };
    if spoiler {
        format!("SPOILER_{base}.{ext}")
    } else {
        format!("{base}.{ext}")
    }
}

/// Parses a short numeric track reference like `"#12"` or `"12"`.
fn parse_short_id(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        digits.parse().ok().filter(|&n| n > 0)
    } else {
        None
    }
}

/// Normalizes `edit_mode` to one of the supported Lyria 4 edit kinds.
fn parse_edit_mode(args: &Value) -> Option<&'static str> {
    match args
        .get("edit_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("inpaint") => Some("inpaint"),
        Some("extend") => Some("extend"),
        Some("prepend") => Some("prepend"),
        Some("insert") => Some("insert"),
        Some("stem") => Some("stem"),
        Some("lyrics") => Some("lyrics"),
        Some("cover") => Some("cover"),
        _ => None,
    }
}

/// Normalizes `reference_mode` (`"style"` vs `"arrange"`).
fn parse_reference_mode(args: &Value) -> Option<&'static str> {
    match args
        .get("reference_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("style") => Some("style"),
        Some("arrange") => Some("arrange"),
        _ => None,
    }
}

/// Composes the final prompt sent to Lyria 4, applying clean framing for `reference_mode`,
/// `edit_mode: "prepend"`, and an explicit `Lyrics:` block when `lyrics` is passed separately.
fn compose_prompt(
    prompt: &str,
    lyrics: Option<&str>,
    edit_mode: Option<&str>,
    reference_mode: Option<&str>,
    has_reference_audio: bool,
) -> String {
    let mut out = prompt.trim().to_string();
    let lower = out.to_ascii_lowercase();

    if has_reference_audio {
        match reference_mode {
            Some("style")
                if !lower.contains("reference")
                    && !lower.contains("inspired by")
                    && !lower.contains("using the") =>
            {
                out = format!(
                    "Using the tempo, harmonic feel, and sonic palette of this instrumental reference, compose a new track: {out}"
                );
            }
            Some("arrange")
                if !lower.contains("timeline")
                    && !lower.contains("intact")
                    && !lower.contains("build around")
                    && !lower.contains("re-perform") =>
            {
                out = format!(
                    "Keep this uploaded instrumental intact on its exact timeline and build the arrangement around it: {out}"
                );
            }
            _ => {}
        }
    } else if edit_mode == Some("prepend")
        && !lower.contains("prepend")
        && !lower.contains("before 0:00")
        && !lower.contains("before the current track")
    {
        // Lyria docs warn that "replace the intro" inpaints in place, whereas "prepend" shifts
        // the existing song intact behind the new intro.
        out = format!(
            "Prepend before 0:00 while keeping the existing song intact right after it: {out}"
        );
    }

    if let Some(lyrics) = lyrics.map(str::trim).filter(|s| !s.is_empty())
        && !out.to_ascii_lowercase().contains("lyrics:")
    {
        out.push_str("\n\nLyrics:\n");
        out.push_str(lyrics);
    }

    out
}

/// Classifies a Discord attachment as a Lyria-supported instrumental audio file (`audio/mpeg` or `audio/wav`).
fn audio_mime(content_type: Option<&str>, filename: &str) -> Option<&'static str> {
    if let Some(ct) = content_type {
        let mime = ct.split(';').next().unwrap_or("").trim();
        if mime.eq_ignore_ascii_case("audio/mpeg") || mime.eq_ignore_ascii_case("audio/mp3") {
            return Some("audio/mpeg");
        }
        if mime.eq_ignore_ascii_case("audio/wav")
            || mime.eq_ignore_ascii_case("audio/x-wav")
            || mime.eq_ignore_ascii_case("audio/wave")
        {
            return Some("audio/wav");
        }
    }
    let ext = filename.rsplit_once('.').map(|(_, e)| e)?;
    if ext.eq_ignore_ascii_case("mp3") {
        Some("audio/mpeg")
    } else if ext.eq_ignore_ascii_case("wav") {
        Some("audio/wav")
    } else {
        None
    }
}

struct AudioAttachment {
    name: String,
    url: String,
    mime: &'static str,
    from_bot: bool,
    channel_id: u64,
}

fn first_supported_audio(
    msg: &Message,
    bot_id: twilight_model::id::Id<twilight_model::id::marker::UserMarker>,
) -> Option<AudioAttachment> {
    let from_bot = msg.author.id == bot_id;
    let channel_id = msg.channel_id.get();
    msg.attachments.iter().find_map(|att| {
        let mime = audio_mime(att.content_type.as_deref(), &att.filename)?;
        Some(AudioAttachment {
            name: att.filename.clone(),
            url: att.url.clone(),
            mime,
            from_bot,
            channel_id,
        })
    })
}

fn has_any_audio_attachment(msg: &Message) -> bool {
    msg.attachments.iter().any(|att| {
        att.content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("audio/"))
            || matches!(
                att.filename
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .as_deref(),
                Some("ogg" | "flac" | "m4a" | "aac" | "opus" | "webm")
            )
    })
}

async fn find_audio_around(ctx: &BotCtx, msg: &Message) -> (Option<AudioAttachment>, bool) {
    if let Some(att) = first_supported_audio(msg, ctx.bot_id) {
        return (Some(att), true);
    }
    let mut saw_other_audio = has_any_audio_attachment(msg);
    if let Some(replied) = &msg.referenced_message {
        if let Some(att) = first_supported_audio(replied, ctx.bot_id) {
            return (Some(att), true);
        }
        saw_other_audio |= has_any_audio_attachment(replied);
        if replied.author.id == ctx.bot_id {
            let before = neighbours(ctx, msg, Page::Before(replied.id)).await;
            let mut after = neighbours(ctx, msg, Page::After(replied.id)).await;
            after.reverse();
            for message in own_run(ctx, before).chain(own_run(ctx, after)) {
                if let Some(att) = first_supported_audio(&message, ctx.bot_id) {
                    return (Some(att), true);
                }
                saw_other_audio |= has_any_audio_attachment(&message);
            }
        }
    }
    (None, saw_other_audio)
}

/// Checks whether the asker replied directly to one of Vivy's own messages containing a tracked
/// Lyria 4 audio attachment, returning its matching [`store::TrackDetail`] if found.
async fn find_replied_bot_track(ctx: &BotCtx, asker: &Asker) -> Option<store::TrackDetail> {
    let msg = get_message(&ctx.http, asker.channel, asker.message)
        .await
        .ok()?;
    let replied = msg.referenced_message.as_deref()?;
    if replied.author.id != ctx.bot_id {
        return None;
    }
    let mut filenames: Vec<String> = Vec::new();
    if let Some(att) = first_supported_audio(replied, ctx.bot_id) {
        filenames.push(att.name);
    }
    if filenames.is_empty() {
        let before = neighbours(ctx, &msg, Page::Before(replied.id)).await;
        let mut after = neighbours(ctx, &msg, Page::After(replied.id)).await;
        after.reverse();
        for message in own_run(ctx, before).chain(own_run(ctx, after)) {
            if let Some(att) = first_supported_audio(&message, ctx.bot_id) {
                filenames.push(att.name);
                break;
            }
        }
    }
    let filename = filenames.into_iter().next()?;
    let channel = asker.channel.get();
    ctx.db
        .read(move |conn| Ok(store::find_by_filename(conn, channel, &filename)?))
        .await
        .ok()
        .flatten()
}

async fn neighbours(ctx: &BotCtx, msg: &Message, which: Page) -> Vec<Message> {
    match get_messages(&ctx.http, msg.channel_id, which, NEIGHBOURS).await {
        Ok(messages) => messages,
        Err(err) => {
            warn!("couldn't read messages around a reply for reference audio: {err:#}");
            Vec::new()
        }
    }
}

fn own_run(ctx: &BotCtx, messages: Vec<Message>) -> impl Iterator<Item = Message> {
    let bot = ctx.bot_id;
    messages
        .into_iter()
        .take_while(move |message| message.author.id == bot)
}

/// Downloaded reference audio ready to pass to Lyria 4, or an auto-matched Vivy track when
/// the caller pointed `reference_audio` at one of Vivy's own generated songs.
enum ReferenceInput {
    Uploaded {
        name: String,
        mime: &'static str,
        data: Vec<u8>,
    },
    MatchedBotTrack(store::TrackDetail),
}

/// Normalizes and validates a `save_to_workspace` path for generated audio before billing.
fn normalize_workspace_audio_path(raw: &str, format: &str) -> Result<String> {
    let clean = crate::util::sandbox::sanitize_rel_path(raw)
        .map_err(|err| user_error(format!("invalid `save_to_workspace` path `{raw}`: {err}")))?
        .to_string_lossy()
        .into_owned();
    let ext = if format.eq_ignore_ascii_case("wav") {
        "wav"
    } else {
        "mp3"
    };
    let lower = clean.to_ascii_lowercase();
    let with_ext = if lower.ends_with(".mp3") || lower.ends_with(".wav") {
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

async fn load_reference_audio(
    ctx: &BotCtx,
    asker: &Asker,
    source: &str,
    allow_bot_chain_upgrade: bool,
) -> Result<ReferenceInput> {
    let source = source.trim();
    if let Some(rel) = source
        .strip_prefix("workspace:")
        .or_else(|| source.strip_prefix("WORKSPACE:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !ctx
            .allows_async("sandbox", asker.guild, asker.channel)
            .await
        {
            return Err(user_error(
                "reading `workspace:` audio isn't allowed here because the sandbox feature is disabled in this channel.",
            ));
        }
        let clean = crate::util::sandbox::sanitize_rel_path(rel)
            .map_err(|err| user_error(format!("invalid workspace audio path `{rel}`: {err}")))?
            .to_string_lossy()
            .into_owned();
        let lower = clean.to_ascii_lowercase();
        let mime = if lower.ends_with(".mp3") {
            "audio/mpeg"
        } else if lower.ends_with(".wav") {
            "audio/wav"
        } else {
            return Err(user_error(
                "Lyria 4 only accepts `.mp3` or `.wav` files as `reference_audio`.",
            ));
        };
        let ws_id =
            crate::util::sandbox::workspace_id_for(asker.guild.map(|g| g.get()), asker.user.get());
        let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
        let data = client
            .read_workspace_bytes(&ws_id, &clean, MAX_REFERENCE_AUDIO_BYTES as u64)
            .await
            .map_err(|err| {
                user_error(format!(
                    "couldn't read `/workspace/{clean}` for `reference_audio`: {err:#}"
                ))
            })?;
        let name = std::path::Path::new(&clean)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("reference.mp3")
            .to_string();
        return Ok(ReferenceInput::Uploaded { name, mime, data });
    }
    let (attachment, saw_other_audio) = if source.eq_ignore_ascii_case(FROM_MESSAGE) {
        let msg = get_message(&ctx.http, asker.channel, asker.message)
            .await
            .context("reading the asker's message")?;
        find_audio_around(ctx, &msg).await
    } else if parse_link(source).is_some() {
        let msg = linked_message(ctx, asker, source).await?;
        (
            first_supported_audio(&msg, ctx.bot_id),
            has_any_audio_attachment(&msg),
        )
    } else {
        return Err(user_error(
            "`reference_audio` must be \"message\", \"workspace:<rel_path>\", or a Discord message link with an MP3 or WAV attachment.",
        ));
    };

    let Some(att) = attachment else {
        if saw_other_audio {
            return Err(user_error(
                "Lyria 4 only accepts MP3 or WAV files as `reference_audio` (purely instrumental, 3s–5min). For editing a song you previously generated, pass `previous_track_id` instead.",
            ));
        }
        return Err(user_error(
            "no MP3 or WAV attachment was found on that message (or the message it replies to). Omit `reference_audio` or ask the user to attach an instrumental MP3/WAV.",
        ));
    };

    // If the audio came from one of Vivy's own generated tracks and the caller didn't already
    // pass `previous_track_id`, chain via `previous_interaction_id` instead of re-uploading
    // (re-uploading vocal songs hits Lyria's `prohibited_content` filter and loses Song Plan state).
    if allow_bot_chain_upgrade && att.from_bot {
        let channel = att.channel_id;
        let filename = att.name.clone();
        if let Some(track) = ctx
            .db
            .read(move |conn| Ok(store::find_by_filename(conn, channel, &filename)?))
            .await?
        {
            return Ok(ReferenceInput::MatchedBotTrack(track));
        }
    }

    let data = media::download(&att.url, MAX_REFERENCE_AUDIO_BYTES)
        .await
        .map_err(|err| {
            user_error(format!(
                "couldn't download reference audio `{}` (limit 50 MB): {err:#}",
                att.name
            ))
        })?;
    Ok(ReferenceInput::Uploaded {
        name: att.name,
        mime: att.mime,
        data,
    })
}

/// Resolves a track selector (`"replied"`, `"latest"`, `"#12"`, `"12"`, or raw `interaction_id`)
/// within the current channel.
async fn resolve_track_selector(
    ctx: &BotCtx,
    asker: &Asker,
    raw: &str,
) -> Result<(String, Option<store::TrackDetail>)> {
    let selector = raw.trim();
    let channel = asker.channel.get();

    if selector.eq_ignore_ascii_case(REPLIED_TRACK) {
        let Some(track) = find_replied_bot_track(ctx, asker).await else {
            return Err(user_error(
                "couldn't match a Vivy Lyria 4 track on the replied-to message. Call `list_music_tracks` to find the track's `#id` or pass `previous_track_id: \"latest\"`.",
            ));
        };
        return Ok((track.interaction_id.clone(), Some(track)));
    }

    if selector.eq_ignore_ascii_case(LATEST_TRACK) {
        if let Some(replied) = find_replied_bot_track(ctx, asker).await {
            return Ok((replied.interaction_id.clone(), Some(replied)));
        }
        let latest = ctx
            .db
            .read(move |conn| Ok(store::latest_in_channel(conn, channel)?))
            .await?;
        let Some(track) = latest else {
            return Err(user_error(
                "there is no previous Lyria 4 track in this channel yet. Omit `previous_track_id` to generate a new song.",
            ));
        };
        return Ok((track.interaction_id.clone(), Some(track)));
    }

    if let Some(short_id) = parse_short_id(selector) {
        let found = ctx
            .db
            .read(move |conn| Ok(store::find_by_id(conn, channel, short_id)?))
            .await?;
        let Some(track) = found else {
            return Err(user_error(format!(
                "track #{short_id} wasn't found in this channel. Call `list_music_tracks` to see recent tracks here."
            )));
        };
        return Ok((track.interaction_id.clone(), Some(track)));
    }

    let id_owned = selector.to_string();
    let found = ctx
        .db
        .read(move |conn| Ok(store::find_by_interaction_id(conn, channel, &id_owned)?))
        .await?;
    let Some(track) = found else {
        return Err(user_error(
            "no Lyria 4 track with that ID was found in this channel. Call `list_music_tracks` to see tracks you can edit here.",
        ));
    };
    Ok((track.interaction_id.clone(), Some(track)))
}

/// Tracks songs currently generating so concurrent calls cannot race past monthly caps.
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
    fn try_reserve(
        &self,
        settings: &Settings,
        generated: u64,
        by_asker: u64,
        user: u64,
        reset_at: i64,
    ) -> Result<Reservation> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = generated.saturating_add(in_flight.total);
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
pub struct Music {
    reservations: Reservations,
}

impl Music {
    async fn run_list_tracks(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        args: &Value,
    ) -> Result<ToolReply> {
        let channel = asker.channel.get();
        if let Some(raw) = args
            .get("track_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (_, found) = resolve_track_selector(ctx, asker, raw).await?;
            let Some(track) = found else {
                return Err(user_error(format!(
                    "no saved details for `{raw}` in this channel. Call `list_music_tracks` with no arguments to list recent tracks."
                )));
            };
            let parent_line = match &track.parent_interaction_id {
                Some(parent_id) => {
                    let p = parent_id.clone();
                    let parent = ctx
                        .db
                        .read(move |conn| Ok(store::find_by_interaction_id(conn, channel, &p)?))
                        .await?;
                    match parent {
                        Some(pt) => format!(" (from #{} `{}`)", pt.id, pt.interaction_id),
                        None => format!(" (from `{parent_id}`)"),
                    }
                }
                None => String::new(),
            };
            let label = track
                .title
                .as_deref()
                .or(track.filename.as_deref())
                .unwrap_or("Untitled track");
            let mode = track.edit_mode.as_deref().unwrap_or("new");
            let mut out = format!(
                "Track #{} — **{}** [{}]{parent_line}\n- `track_id`: `{}`\n- Created: <t:{}:R> by <@{}>",
                track.id, label, mode, track.interaction_id, track.at, track.user_id
            );
            if let Some(filename) = &track.filename {
                out.push_str(&format!("\n- File: `{filename}`"));
            }
            out.push_str(&format!(
                "\n- Prompt: {}",
                crate::util::shorten(&track.prompt, 600)
            ));
            match &track.lyrics {
                Some(lyrics) if !lyrics.trim().is_empty() => {
                    out.push_str(&format!(
                        "\n\nSong Plan / Lyrics:\n{}",
                        crate::util::shorten(lyrics, MAX_INSPECT_LYRICS_CHARS)
                    ));
                }
                _ => out.push_str("\n\n*(No Song Plan or lyrics text returned for this track.)*"),
            }
            return Ok(out.into());
        }

        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 10) as usize)
            .unwrap_or(5);
        let tracks = ctx
            .db
            .read(move |conn| Ok(store::recent_in_channel(conn, channel, limit)?))
            .await?;
        if tracks.is_empty() {
            return Ok("No Lyria 4 tracks have been generated in this channel yet."
                .to_string()
                .into());
        }

        // Map interaction_id -> #id among fetched rows for compact lineage display.
        let id_map: HashMap<&str, i64> = tracks
            .iter()
            .map(|t| (t.interaction_id.as_str(), t.id))
            .collect();

        let mut lines = Vec::with_capacity(tracks.len() + 2);
        lines.push(format!(
            "Recent Lyria 4 tracks in this channel (newest first, {} shown):",
            tracks.len()
        ));
        for t in &tracks {
            let label = t
                .title
                .as_deref()
                .or(t.filename.as_deref())
                .unwrap_or("Untitled");
            let mode = t.edit_mode.as_deref().unwrap_or("new");
            let lineage = match t.parent_interaction_id.as_deref() {
                Some(pid) => match id_map.get(pid) {
                    Some(parent_num) => format!(" from #{parent_num}"),
                    None => format!(" from `{}`", crate::util::shorten(pid, 18)),
                },
                None => String::new(),
            };
            let has_plan = if t.lyrics.as_deref().is_some_and(|l| !l.trim().is_empty()) {
                "has Song Plan"
            } else {
                "no Song Plan"
            };
            lines.push(format!(
                "- **#{}** `{}` [{mode}{lineage}] — {} ({has_plan}, <t:{}:R>): {}",
                t.id,
                t.interaction_id,
                label,
                t.at,
                crate::util::shorten(&t.prompt, 120)
            ));
        }
        lines.push(
            "Pass `#id` or `track_id` to `list_music_tracks` to read its full Song Plan/timestamps, or to `generate_music`'s `previous_track_id` to edit or branch from it.".to_string(),
        );
        Ok(lines.join("\n").into())
    }
}

fn music_tab() -> DashboardTab {
    DashboardTab {
        key: "music",
        emoji: "🎵",
        label: "Music",
        order: 48,
        group: DashboardGroup::Personal,
    }
}

#[async_trait]
impl Feature for Music {
    fn name(&self) -> &'static str {
        "music"
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn dashboard_tabs(&self, ctx: &BotCtx, _req: &DashboardCtx) -> Vec<DashboardTab> {
        if ctx.ai.music.is_none() {
            return Vec::new();
        }
        vec![music_tab()]
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        if ctx.ai.music.is_none() {
            return Ok(Vec::new());
        }
        let guild = req.guild.map(|g| g.get());
        let user = req.user.get();
        let since = month_start(Utc::now());
        let settings: Settings = ctx.config.feature("music")?;
        let (total, by_user) = ctx
            .db
            .read(move |conn| {
                Ok((
                    store::count_for_scope(conn, guild, user)?,
                    store::generated_for_since(conn, user, since)?,
                ))
            })
            .await?;
        let quota = if settings.per_user_monthly_songs > 0 {
            format!(
                " · {by_user}/{} this month",
                settings.per_user_monthly_songs
            )
        } else {
            String::new()
        };
        let detail = if total == 0 {
            format!("No tracks yet{quota}")
        } else {
            format!("{}{quota}", count(total, "track"))
        };
        Ok(vec![DashboardSummary {
            tab: music_tab(),
            detail,
        }])
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        if tab != "music" {
            return Ok(None);
        }
        if ctx.ai.music.is_none() {
            return Err(user_error(
                "Music generation isn't set up (no GEMINI_API_KEY).",
            ));
        }
        Ok(Some(
            render_music_dashboard(ctx, req.guild.map(|g| g.get()), req.user.get(), 0).await?,
        ))
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        let guild = i.guild_id.map(|g| g.get());
        let user = i.user.id.get();
        let parts: Vec<&str> = action.split(':').collect();
        match parts.as_slice() {
            ["page", p] | ["refresh", p] => {
                let page: usize = p.parse().unwrap_or(0);
                i.defer(ctx).await?;
                let draft = render_music_dashboard(ctx, guild, user, page).await?;
                i.edit_response(ctx, draft).await?;
                Ok(())
            }
            ["sel", p] => {
                let page: usize = p.parse().unwrap_or(0);
                let id: i64 = i
                    .values
                    .first()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| user_error("Pick a track from the menu."))?;
                i.defer(ctx).await?;
                let draft = render_music_detail(ctx, guild, user, id, page).await?;
                i.edit_response(ctx, draft).await?;
                Ok(())
            }
            _ => Err(user_error("That music button is out of date.")),
        }
    }

    fn tools(&self) -> Vec<ToolDef> {
        if !has_key() {
            return Vec::new();
        }
        vec![
            ToolDef {
                name: GENERATE_TOOL,
                description: "Compose or iteratively edit a 48 kHz stereo song (~45s–5min) with Google Lyria 4 and attach it to your reply (only when asked). \
NEW SONGS: lead with genre/era (or hybrid), tempo (50–200 BPM), key, target duration (~45s–5min), instruments + playing style + studio/reverb cues, section flow (`[Intro] -> [Verse] -> [Chorus]` or `[0:00 - 0:20]` timestamps), and vocal profile (`female soprano/alto`, `male tenor/baritone`, `duet`, `choir`, `wordless vocals`) — Lyria defaults to vocals, so write `instrumental only, no vocals` for instrumentals. Write in the desired vocal language; describe sound/era, never specific real artists. Pass custom lyrics in `lyrics` with `[Section]` tags and `(backing/echo)` parentheses. \
MULTI-TURN EDITS (`previous_track_id`): inspect the prior Song Plan first with `list_music_tracks` if needed. For inpainting, target a full named section or a 10+ second `M:SS`–`M:SS` window and explicitly state what stays unchanged. For intros before `0:00`, use `edit_mode: \"prepend\"` (not \"replace the intro\"). For stem edits, change ONE stem per call (chain turns for multiple stems). Branch by passing any earlier `#id` or `track_id`. \
AUDIO REFERENCES (`reference_audio`): purely instrumental MP3/WAV only (3s–5min; vocals/speech/humming fail with `prohibited_content`). Pick `reference_mode: \"style\"` (new track from ~30s groove/palette) or `\"arrange\"` (timeline-locked band/vocals/instrument swap). Never re-upload a song you generated — use `previous_track_id`.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "Musical direction (genre/era, BPM, key, duration, instruments & playing style, mix/reverb, structure/timestamps, vocal profile or instrumental-only) or targeted edit instructions referencing sections / 10+ s `M:SS–M:SS` spans + what stays unchanged."
                        },
                        "lyrics": {
                            "type": "string",
                            "description": "Optional custom lyrics (formatted with `[Intro]`, `[Verse 1]`, `[Chorus]`, `[Bridge]` tags and `(echo/backing)` parentheses). Automatically appended under a `Lyrics:` header."
                        },
                        "previous_track_id": {
                            "type": "string",
                            "description": "Prior Lyria 4 track to edit or branch from: `\"replied\"` (Vivy song being replied to), `\"latest\"` (replied-to Vivy song if any, else channel's newest), `#id` (e.g. `\"#3\"` from `list_music_tracks`), or raw `track_id`. Omit for a brand-new song."
                        },
                        "edit_mode": {
                            "type": "string",
                            "enum": ["inpaint", "extend", "prepend", "insert", "stem", "lyrics", "cover"],
                            "description": "Optional edit operation hint when `previous_track_id` is set: `inpaint` (replace section/10+s span), `extend` (append ending), `prepend` (add intro before 0:00), `insert` (add section between existing ones), `stem` (isolate/add/remove/swap ONE layer), `lyrics` (rewrite/translate lines), or `cover` (flip genre / strip vocals)."
                        },
                        "reference_audio": {
                            "type": "string",
                            "description": "Optional purely instrumental MP3/WAV clip (3s–5min): `\"message\"` (asker's or replied-to message), `\"workspace:<rel_path>\"` (file under sandbox `/workspace`), or a Discord message link. Must contain NO singing, speech, or humming."
                        },
                        "reference_mode": {
                            "type": "string",
                            "enum": ["style", "arrange"],
                            "description": "When `reference_audio` is set: `style` (compose a new track inspired by the clip's groove/palette) or `arrange` (lock to the uploaded timeline to build a band, add vocals, or swap instruments)."
                        },
                        "save_to_workspace": {
                            "type": "string",
                            "description": "Optional relative path under `/workspace` (e.g. `\"music/beat.mp3\"`) to save the generated audio directly for `sandbox_run` mixing/mastering or `pages.kirei.moe` pages without needing to re-download from Discord."
                        },
                        "attach": {
                            "type": "boolean",
                            "description": "Whether to attach the generated audio file to your Discord reply (defaults to true, or false when `save_to_workspace` is set)."
                        },
                        "title": {
                            "type": "string",
                            "description": "Optional short title used for the audio filename."
                        },
                        "format": {
                            "type": "string",
                            "enum": ["mp3", "wav"],
                            "description": "Output format override (default `mp3`; `wav` is uncompressed 48 kHz PCM and much larger)."
                        },
                        "spoiler": {
                            "type": "boolean",
                            "description": "Mark the attached audio file as a Discord spoiler (default false)."
                        }
                    },
                    "required": ["prompt"]
                }),
            },
            ToolDef {
                name: LIST_TOOL,
                description: "List recent Lyria 4 tracks in this channel or inspect one track's full Song Plan, section timestamps, lyrics, and parent branch lineage (free, read-only). Call this before editing an older track, branching back to an earlier version, or checking exact section names/timestamps.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "track_id": {
                            "type": "string",
                            "description": "Inspect one specific track (`\"replied\"`, `\"latest\"`, `#id` like `\"#3\"`, or raw `track_id`) to read its full Song Plan / lyrics / timestamps. Omit to list recent tracks."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 10,
                            "description": "How many recent tracks to list when `track_id` is omitted (default 5)."
                        }
                    }
                }),
            },
        ]
    }

    fn tool_status(&self, tool: &str, _args: &Value) -> Option<&'static str> {
        if tool == LIST_TOOL {
            return Some("🎵 Checking recent tracks…");
        }
        Some("🎵 Composing song with Lyria 4, this can take a minute…")
    }

    fn dynamic_tool_status(&self, tool: &str, args: &Value) -> Option<String> {
        if tool == LIST_TOOL {
            let has_id = args
                .get("track_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            return Some(
                if has_id {
                    "🎵 Checking track Song Plan…"
                } else {
                    "🎵 Checking recent tracks…"
                }
                .to_string(),
            );
        }
        let has_prev = args
            .get("previous_track_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let edit_mode = parse_edit_mode(args);
        if has_prev || edit_mode.is_some() {
            let label = match edit_mode {
                Some("extend") => "🎵 Extending track with Lyria 4…",
                Some("prepend") => "🎵 Prepending intro with Lyria 4…",
                Some("insert") => "🎵 Inserting section with Lyria 4…",
                Some("stem") => "🎵 Editing stem with Lyria 4…",
                Some("lyrics") => "🎵 Editing lyrics with Lyria 4…",
                Some("cover") => "🎵 Remixing track with Lyria 4…",
                _ => "🎵 Editing track with Lyria 4…",
            };
            return Some(label.to_string());
        }
        let has_ref = args
            .get("reference_audio")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_ref {
            let label = match parse_reference_mode(args) {
                Some("arrange") => "🎵 Arranging from audio reference with Lyria 4…",
                _ => "🎵 Composing from style reference with Lyria 4…",
            };
            return Some(label.to_string());
        }
        Some("🎵 Composing song with Lyria 4…".to_string())
    }

    fn tool_concurrency(&self, tool: &str, _args: &Value) -> ToolConcurrency {
        if tool == LIST_TOOL {
            ToolConcurrency::ReadOnly
        } else {
            ToolConcurrency::Mutating
        }
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        if name == LIST_TOOL {
            return self.run_list_tracks(ctx, asker, args).await;
        }

        let music = ctx
            .ai
            .music
            .as_ref()
            .ok_or_else(|| user_error("music generation isn't set up (no GEMINI_API_KEY)"))?;
        let settings: Settings = ctx.config.feature("music")?;
        let raw_prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| user_error("give a prompt describing the song or edit"))?;
        let custom_lyrics = args
            .get("lyrics")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let edit_mode = parse_edit_mode(args);
        let reference_mode = parse_reference_mode(args);

        let format = args
            .get("format")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| f.eq_ignore_ascii_case("mp3") || f.eq_ignore_ascii_case("wav"))
            .unwrap_or(&settings.format);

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
                        "saving generated music to `/workspace` isn't allowed here because the sandbox feature is disabled in this channel.",
                    ));
                }
                let normalized = normalize_workspace_audio_path(raw, format)?;
                let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
                if !client.is_configured_and_present() || client.health().await.is_err() {
                    return Err(user_error(
                        "saving generated music to `/workspace` isn't available right now because the sandbox daemon is unavailable.",
                    ));
                }
                Some(normalized)
            }
            None => None,
        };
        let attach = args
            .get("attach")
            .and_then(Value::as_bool)
            .unwrap_or(save_workspace_path.is_none());
        if !attach && save_workspace_path.is_none() {
            return Err(user_error(
                "`attach: false` requires `save_to_workspace` so the generated song isn't discarded.",
            ));
        }

        let now = Utc::now();
        let since = month_start(now);
        let reset_at = next_month_start(now);
        let user = asker.user.get();
        let ((generated, _), by_asker, reservation) = {
            let _gate = self.reservations.gate.lock().await;
            let ((generated, usd), by_asker) = ctx
                .db
                .read(move |conn| {
                    Ok((
                        store::generated_since(conn, since)?,
                        store::generated_for_since(conn, user, since)?,
                    ))
                })
                .await?;
            let reservation = self
                .reservations
                .try_reserve(&settings, generated, by_asker, user, reset_at)?;
            ((generated, usd), by_asker, reservation)
        };

        let (mut previous_interaction_id, mut parent_track) = match args
            .get("previous_track_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(selector) => {
                let (id, detail) = resolve_track_selector(ctx, asker, selector).await?;
                (Some(id), detail)
            }
            None => (None, None),
        };

        let mut auto_chained_note: Option<String> = None;
        let loaded_audio = match args
            .get("reference_audio")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(source) => {
                match load_reference_audio(ctx, asker, source, previous_interaction_id.is_none())
                    .await?
                {
                    ReferenceInput::Uploaded { name, mime, data } => Some((name, mime, data)),
                    ReferenceInput::MatchedBotTrack(track) => {
                        auto_chained_note = Some(format!(
                            " Chained onto your previous track #{} (`{}`) via `previous_interaction_id` instead of re-uploading audio.",
                            track.id, track.interaction_id
                        ));
                        previous_interaction_id = Some(track.interaction_id.clone());
                        parent_track = Some(track);
                        None
                    }
                }
            }
            None => None,
        };

        let final_prompt = compose_prompt(
            raw_prompt,
            custom_lyrics,
            edit_mode,
            reference_mode,
            loaded_audio.is_some(),
        );

        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let spoiler = args
            .get("spoiler")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let audio_ref = loaded_audio
            .as_ref()
            .map(|(name, mime, data)| AudioReference {
                name,
                mime_type: mime,
                data,
            });

        let request = MusicRequest {
            model: &settings.model,
            prompt: &final_prompt,
            previous_interaction_id: previous_interaction_id.as_deref(),
            audio_reference: audio_ref,
            format,
            job: "music",
        };

        let track = music.generate(&request).await?;
        info!(
            channel = %asker.channel,
            model = %settings.model,
            track_id = %track.interaction_id,
            edit_mode = ?edit_mode,
            bytes = track.data.len(),
            usd = track.usd,
            "generated music track"
        );

        let name_seed = title.as_deref().unwrap_or(raw_prompt);
        let filename = output_filename(name_seed, &track.format, spoiler);
        let stored_mode = edit_mode.map(str::to_string).or_else(|| {
            if previous_interaction_id.is_some() {
                Some("edit".to_string())
            } else if loaded_audio.is_some() {
                Some(
                    match reference_mode {
                        Some("arrange") => "arrange",
                        _ => "style_ref",
                    }
                    .to_string(),
                )
            } else {
                None
            }
        });

        let record = store::TrackRecord {
            guild_id: asker.guild.map(|g| g.get()),
            channel_id: asker.channel.get(),
            user_id: asker.user.get(),
            interaction_id: track.interaction_id.clone(),
            parent_interaction_id: previous_interaction_id,
            model: settings.model.clone(),
            title: title.clone(),
            filename: Some(filename.clone()),
            edit_mode: stored_mode,
            prompt: final_prompt,
            lyrics: track.lyrics.clone(),
            usd: track.usd,
            at: Utc::now().timestamp(),
        };
        let row_id = {
            let _gate = self.reservations.gate.lock().await;
            let row_id = ctx
                .db
                .call(move |conn| Ok(store::record(conn, &record)?))
                .await?;
            drop(reservation);
            row_id
        };

        let allowance = remaining_allowance_note(
            &settings,
            generated.saturating_add(1),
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
                .write_workspace_file(&ws_id, rel, &track.data)
                .await
                .map_err(|err| {
                    user_error(format!(
                        "generated track #{row_id}, but couldn't save it to `/workspace/{rel}`: {err:#}"
                    ))
                })?;
            saved_ws_note = Some(format!("/workspace/{rel}"));
        }

        let upload_limit = ctx.upload_limit(asker.guild);
        let mut will_attach = attach;
        if will_attach && track.data.len() > upload_limit {
            let size_mb = track.data.len() as f64 / (1024.0 * 1024.0);
            let limit_mb = upload_limit as f64 / (1024.0 * 1024.0);
            // Preserve the billed track in `/workspace/music/<filename>` if sandbox is available.
            if saved_ws_note.is_none()
                && ctx
                    .allows_async("sandbox", asker.guild, asker.channel)
                    .await
            {
                let fallback_rel = format!("music/{filename}");
                if let Ok(clean_pb) = crate::util::sandbox::sanitize_rel_path(&fallback_rel) {
                    let clean_rel = clean_pb.to_string_lossy().into_owned();
                    let ws_id = crate::util::sandbox::workspace_id_for(
                        asker.guild.map(|g| g.get()),
                        asker.user.get(),
                    );
                    let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
                    if client
                        .write_workspace_file(&ws_id, &clean_rel, &track.data)
                        .await
                        .is_ok()
                    {
                        saved_ws_note = Some(format!("/workspace/{clean_rel}"));
                    }
                }
            }
            if let Some(saved) = &saved_ws_note {
                will_attach = false;
                warn!(
                    row_id,
                    size_mb,
                    limit_mb,
                    saved = %saved,
                    "music track exceeded Discord upload limit; saved to workspace instead"
                );
            } else {
                let hint = if track.format == "wav" {
                    " Try calling `generate_music` again with `format: \"mp3\"` (much smaller) or `save_to_workspace`."
                } else {
                    " Try a shorter target duration or `save_to_workspace`."
                };
                return Err(user_error(format!(
                    "the generated {} file ({size_mb:.1} MB) is larger than this server's {limit_mb:.0} MB Discord upload limit (track #{row_id}, `track_id`: `{}`).{hint}{allowance}",
                    track.format.to_uppercase(),
                    track.interaction_id,
                )));
            }
        }

        let note_label = title.as_deref().unwrap_or(raw_prompt);
        let note = if track.interaction_id.is_empty() {
            format!("[Song you generated | #{row_id}] {note_label}")
        } else {
            format!(
                "[Song you generated | #{row_id} | track_id: {}] {note_label}",
                track.interaction_id
            )
        };

        let size_mb = track.data.len() as f64 / (1024.0 * 1024.0);
        let mut text = match (will_attach, saved_ws_note.as_deref()) {
            (true, Some(ws)) => format!(
                "Track #{row_id} (`{filename}`, {size_mb:.1} MB) is ready — attached to your answer and saved to `{ws}`."
            ),
            (true, None) => format!(
                "Track #{row_id} (`{filename}`, {size_mb:.1} MB) is ready and goes out attached to your answer."
            ),
            (false, Some(ws)) if attach => format!(
                "Track #{row_id} (`{filename}`, {size_mb:.1} MB) exceeded Discord's upload limit, so it was saved to `{ws}` instead (transcode or trim it via `sandbox_run` to attach)."
            ),
            (false, Some(ws)) => format!(
                "Track #{row_id} (`{filename}`, {size_mb:.1} MB) was saved to `{ws}` without posting to Discord (ready for `sandbox_run` or `antigravity_task`)."
            ),
            (false, None) => format!("Track #{row_id} (`{filename}`, {size_mb:.1} MB) is ready."),
        };
        if let Some(parent) = &parent_track {
            text.push_str(&format!(" Edited from #{}.", parent.id));
        }
        if !track.interaction_id.is_empty() {
            text.push_str(&format!(
                " `track_id`: `{}` (pass `\"#{row_id}\"` or this ID in `previous_track_id` for follow-up edits or branching).",
                track.interaction_id
            ));
        }
        if let Some(note) = auto_chained_note {
            text.push_str(&note);
        }
        if track.used_files_api {
            text.push_str(
                " Note: the >10 MB audio reference used the Gemini Files API, so follow-up edit turns on this chain stay editable for 48 hours.",
            );
        }
        text.push_str(&allowance);
        if let Some(lyrics) = &track.lyrics {
            let trimmed = crate::util::shorten(lyrics, MAX_LYRICS_CHARS);
            let extra = if lyrics.chars().count() > MAX_LYRICS_CHARS {
                "\n*(Trimmed — call `list_music_tracks` with this track `#id` to read the full Song Plan.)*"
            } else {
                ""
            };
            text.push_str(&format!("\n\nSong Plan / Lyrics:\n{trimmed}{extra}"));
        }

        let files = if will_attach {
            vec![ReplyFile {
                name: filename,
                data: track.data,
                note,
            }]
        } else {
            Vec::new()
        };

        Ok(ToolReply {
            text,
            images: Vec::new(),
            files,
            opened: Vec::new(),
        })
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        if !has_key() {
            return Ok(Vec::new());
        }
        let settings: Settings = ctx.config.feature("music")?;
        let since = month_start(Utc::now());
        let (generated, usd) = ctx
            .db
            .read(move |conn| Ok(store::generated_since(conn, since)?))
            .await?;
        let songs = match settings.monthly_songs {
            0 => generated.to_string(),
            limit => format!("{generated} / {limit}"),
        };
        Ok(vec![
            Stat::new("Songs this month", songs),
            Stat::new("Cost", format!("${usd:.2}")),
        ])
    }
}

const DASHBOARD_PAGE_SIZE: usize = 8;

async fn render_music_dashboard(
    ctx: &BotCtx,
    guild: Option<u64>,
    user: u64,
    page: usize,
) -> Result<Draft> {
    let settings: Settings = ctx.config.feature("music")?;
    let now = Utc::now();
    let since = month_start(now);
    let reset_at = next_month_start(now);
    let (tracks, (global_used, _), user_used) = ctx
        .db
        .read(move |conn| {
            Ok((
                store::recent_for_scope(conn, guild, user, 40)?,
                store::generated_since(conn, since)?,
                store::generated_for_since(conn, user, since)?,
            ))
        })
        .await?;

    let mut quota_parts = Vec::new();
    if settings.per_user_monthly_songs > 0 {
        quota_parts.push(format!(
            "You: {user_used}/{}",
            settings.per_user_monthly_songs
        ));
    }
    if settings.monthly_songs > 0 {
        quota_parts.push(format!(
            "Server-wide: {global_used}/{}",
            settings.monthly_songs
        ));
    }
    let quota_line = if quota_parts.is_empty() {
        format!("-# Model: `{}`", settings.model)
    } else {
        format!("-# {} · resets <t:{reset_at}:R>", quota_parts.join(" · "))
    };

    let total_pages = tracks.len().div_ceil(DASHBOARD_PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * DASHBOARD_PAGE_SIZE;
    let slice = &tracks[start..(start + DASHBOARD_PAGE_SIZE).min(tracks.len())];

    let mut lines = vec!["## 🎵 Music Tracks".to_string(), quota_line];
    if tracks.is_empty() {
        lines.push(
            "\nNo Lyria 4 tracks recorded here yet.\nMention `@Vivy` in chat to compose a song!"
                .to_string(),
        );
    } else {
        lines.push(String::new());
        for t in slice {
            let label = t
                .title
                .as_deref()
                .or(t.filename.as_deref())
                .unwrap_or("Untitled track");
            let mode = t
                .edit_mode
                .as_deref()
                .map(|m| format!(" *({m})*"))
                .unwrap_or_default();
            lines.push(format!(
                "• **#{}** **{}**{mode} — <t:{}:R> · <@{}>",
                t.id,
                shorten(label, 50),
                t.at,
                t.user_id,
            ));
        }
        if total_pages > 1 {
            lines.push(format!(
                "\n-# Page {} of {total_pages} · {} total",
                page + 1,
                count(tracks.len(), "recent track")
            ));
        }
    }

    let mut children = vec![v2_text(shorten(&lines.join("\n"), 3900)), v2_separator()];

    if !slice.is_empty() {
        let options = slice.iter().map(|t| {
            let label = t
                .title
                .as_deref()
                .or(t.filename.as_deref())
                .unwrap_or("Untitled track");
            let desc = shorten(&t.prompt.replace('\n', " "), 95);
            menu_option(
                shorten(&format!("#{} · {label}", t.id), 100),
                t.id.to_string(),
            )
            .description(desc)
        });
        let select = menu(format!("music:sel:{page}"), options)
            .placeholder("Inspect a track's Song Plan & lyrics…");
        children.push(menu_row(select));
    }

    let mut nav = Vec::new();
    if total_pages > 1 {
        nav.push(
            button(
                format!("music:page:{}", page.saturating_sub(1)),
                "Prev",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("◀️"))
            .disabled(page == 0),
        );
        nav.push(
            button(
                format!("music:page:{}", (page + 1).min(total_pages - 1)),
                "Next",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("▶️"))
            .disabled(page + 1 >= total_pages),
        );
    }
    nav.push(
        button(
            format!("music:refresh:{page}"),
            "Refresh",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
    );
    nav.push(dashboard_back_button());
    children.push(buttons(nav));

    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(VIVY_TEAL), children)]))
}

async fn render_music_detail(
    ctx: &BotCtx,
    guild: Option<u64>,
    user: u64,
    id: i64,
    return_page: usize,
) -> Result<Draft> {
    let track = ctx
        .db
        .read(move |conn| Ok(store::find_by_id_in_scope(conn, guild, user, id)?))
        .await?
        .ok_or_else(|| user_error(format!("Track #{id} wasn't found here.")))?;

    let title = track
        .title
        .as_deref()
        .or(track.filename.as_deref())
        .unwrap_or("Untitled track");
    let mut lines = vec![
        format!("## 🎵 Track #{} — {}", track.id, shorten(title, 60)),
        format!(
            "**By:** <@{}> · **Created:** <t:{}:R> · **Model:** `{}`",
            track.user_id, track.at, track.model
        ),
    ];
    if let Some(mode) = &track.edit_mode {
        lines.push(format!("**Mode:** `{mode}`"));
    }
    if let Some(parent) = &track.parent_interaction_id {
        lines.push(format!("**Branched from:** `{}`", shorten(parent, 40)));
    }
    if !track.interaction_id.is_empty() {
        lines.push(format!(
            "-# Pass `#{}` to `@Vivy` in the same channel to edit or branch this track.",
            track.id
        ));
    }
    lines.push(format!("\n**Prompt**\n{}", shorten(&track.prompt, 700)));
    if let Some(lyrics) = &track.lyrics {
        lines.push(format!(
            "\n**Song Plan / Lyrics**\n{}",
            shorten(lyrics, 2400)
        ));
    }

    let nav = vec![
        button(
            format!("music:page:{return_page}"),
            "Back",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("⬅️")),
        dashboard_back_button(),
    ];
    Ok(Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(VIVY_TEAL),
            vec![
                v2_text(shorten(&lines.join("\n"), 3900)),
                v2_separator(),
                buttons(nav),
            ],
        )]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::errors::is_user_error;
    use crate::util::discord::test_message;
    use twilight_model::channel::Attachment;
    use twilight_model::id::Id;

    fn attachment(filename: &str, content_type: Option<&str>) -> Attachment {
        serde_json::from_value(json!({
            "id": "1",
            "filename": filename,
            "size": 100,
            "url": format!("https://cdn.discordapp.com/attachments/1/2/{filename}"),
            "proxy_url": format!("https://media.discordapp.net/attachments/1/2/{filename}"),
            "content_type": content_type,
        }))
        .unwrap()
    }

    #[test]
    fn slugifies_output_filenames_and_spoiler_prefix() {
        assert_eq!(
            output_filename("Neon Streets After Rain!", "mp3", false),
            "neon-streets-after-rain.mp3"
        );
        assert_eq!(
            output_filename("Piano Nocturne", "wav", true),
            "SPOILER_piano-nocturne.wav"
        );
        assert_eq!(output_filename("🎵🎶", "mp3", false), "track.mp3");
    }

    #[test]
    fn parses_short_track_ids() {
        assert_eq!(parse_short_id("#7"), Some(7));
        assert_eq!(parse_short_id("42"), Some(42));
        assert_eq!(parse_short_id(" #12 "), Some(12));
        assert_eq!(parse_short_id("#0"), None);
        assert_eq!(parse_short_id("latest"), None);
        assert_eq!(parse_short_id("int_abc123"), None);
    }

    #[test]
    fn composes_lyrics_prepend_and_reference_mode_framing() {
        let with_lyrics = compose_prompt(
            "Upbeat synthwave at 118 BPM in A minor",
            Some("[Verse 1]\nNeon rain (rain)"),
            None,
            None,
            false,
        );
        assert!(with_lyrics.contains("\n\nLyrics:\n[Verse 1]\nNeon rain (rain)"));

        // Does not duplicate Lyrics: header if already present in prompt.
        let already = compose_prompt(
            "Synthwave\n\nLyrics:\n[Chorus]\nStay",
            Some("[Chorus]\nStay"),
            None,
            None,
            false,
        );
        assert_eq!(already.matches("Lyrics:").count(), 1);

        // Prepend guard adds explicit prepend phrasing when missing.
        let prepended = compose_prompt(
            "Add a 15-second rain and Rhodes intro",
            None,
            Some("prepend"),
            None,
            false,
        );
        assert!(prepended.starts_with("Prepend before 0:00"));

        // Reference mode framing guides Lyria's timeline lock vs style conditioning.
        let styled = compose_prompt("Lo-fi jazz-hop at 85 BPM", None, None, Some("style"), true);
        assert!(styled.contains("instrumental reference, compose a new track"));

        let arranged = compose_prompt(
            "Add brushed drums, upright bass, and soulful vocals",
            None,
            None,
            Some("arrange"),
            true,
        );
        assert!(arranged.contains("exact timeline"));
    }

    #[test]
    fn detects_mp3_and_wav_attachments() {
        assert_eq!(
            audio_mime(Some("audio/mpeg"), "clip.bin"),
            Some("audio/mpeg")
        );
        assert_eq!(
            audio_mime(Some("audio/x-wav; charset=binary"), "x"),
            Some("audio/wav")
        );
        assert_eq!(audio_mime(None, "sketch.WAV"), Some("audio/wav"));
        assert_eq!(audio_mime(None, "beat.mp3"), Some("audio/mpeg"));
        assert_eq!(audio_mime(Some("audio/ogg"), "voice-message.ogg"), None);

        let mut msg = test_message(json!({}));
        msg.attachments = vec![
            attachment("voice.ogg", Some("audio/ogg")),
            attachment("piano.wav", Some("audio/wav")),
        ];
        let found = first_supported_audio(&msg, Id::new(999)).unwrap();
        assert_eq!(found.name, "piano.wav");
        assert_eq!(found.mime, "audio/wav");
        assert!(!found.from_bot);
    }

    #[test]
    fn enforces_global_and_per_user_limits_with_in_flight_reservations() {
        let settings = Settings {
            monthly_songs: 2,
            per_user_monthly_songs: 1,
            ..Settings::default()
        };
        let reservations = Reservations::default();
        let reset_at = 1_800_000_000;

        // First slot for user 1 succeeds.
        let r1 = reservations
            .try_reserve(&settings, 0, 0, 1, reset_at)
            .unwrap();
        // Second concurrent slot for user 1 hits per-user limit.
        let err = reservations
            .try_reserve(&settings, 0, 0, 1, reset_at)
            .err()
            .unwrap();
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("1 songs for this month"));

        // Concurrent slot for user 2 succeeds (2 total in flight).
        let r2 = reservations
            .try_reserve(&settings, 0, 0, 2, reset_at)
            .unwrap();
        // Third concurrent slot hits global limit.
        let err = reservations
            .try_reserve(&settings, 0, 0, 3, reset_at)
            .err()
            .unwrap();
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("2 of 2"));

        // Dropping releases the reservations.
        drop(r1);
        drop(r2);
        let _r3 = reservations
            .try_reserve(&settings, 0, 0, 1, reset_at)
            .unwrap();
    }

    #[test]
    fn dynamic_tool_status_reflects_mode() {
        let feature = Music::default();
        assert_eq!(
            feature
                .dynamic_tool_status(LIST_TOOL, &json!({}))
                .as_deref(),
            Some("🎵 Checking recent tracks…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(LIST_TOOL, &json!({"track_id": "#3"}))
                .as_deref(),
            Some("🎵 Checking track Song Plan…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(GENERATE_TOOL, &json!({"prompt": "lofi beat"}))
                .as_deref(),
            Some("🎵 Composing song with Lyria 4…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(
                    GENERATE_TOOL,
                    &json!({"prompt": "add guitar solo", "previous_track_id": "latest", "edit_mode": "stem"})
                )
                .as_deref(),
            Some("🎵 Editing stem with Lyria 4…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(
                    GENERATE_TOOL,
                    &json!({"prompt": "add 30s outro", "previous_track_id": "#2", "edit_mode": "extend"})
                )
                .as_deref(),
            Some("🎵 Extending track with Lyria 4…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(
                    GENERATE_TOOL,
                    &json!({"prompt": "remix", "reference_audio": "message", "reference_mode": "arrange"})
                )
                .as_deref(),
            Some("🎵 Arranging from audio reference with Lyria 4…")
        );
    }

    #[test]
    fn remaining_allowance_note_formats_cleanly() {
        let settings = Settings::default();
        let note = remaining_allowance_note(&settings, 12, 3, 1_800_000_000);
        assert_eq!(
            note,
            " Quota: 17 of 20 left for this user, 88 of 100 left overall (resets <t:1800000000:R>)."
        );

        let unlimited = Settings {
            monthly_songs: 0,
            per_user_monthly_songs: 0,
            ..Settings::default()
        };
        assert_eq!(
            remaining_allowance_note(&unlimited, 5, 2, 1_800_000_000),
            ""
        );
    }

    async fn test_ctx(config_toml: &str, with_music: bool) -> BotCtx {
        use tokio_util::task::TaskTracker;
        use twilight_cache_inmemory::InMemoryCache;
        use twilight_http::Client as Http;
        use twilight_model::id::marker::ApplicationMarker;

        let config: crate::core::config::Config = toml::from_str(config_toml).unwrap();
        let music_client = with_music
            .then(|| crate::ai::Music::new(reqwest::Client::new(), "test-key".into(), None));
        let ai = crate::ai::Ai::new(None, None, Vec::new(), Vec::new(), None, music_client);
        let db = crate::core::db::Db::open_in_memory().await.unwrap();
        db.call(|conn| crate::core::db::migrate(conn, "music", store::MIGRATIONS))
            .await
            .unwrap();
        BotCtx {
            http: Arc::new(Http::builder().token("Bot test".to_string()).build()),
            cache: Arc::new(InMemoryCache::new()),
            gateway: Arc::new(crate::core::gateway::Gateway::new(Vec::new())),
            application_id: Id::<ApplicationMarker>::new(10),
            commands: Arc::new(Vec::new()),
            db,
            config: Arc::new(config),
            ai,
            web: reqwest::Client::new(),
            events: tokio::sync::broadcast::channel(8).0,
            shutdown: tokio_util::sync::CancellationToken::new(),
            tasks: TaskTracker::new(),
            timers: crate::core::timers::Timers::default(),
            features: Arc::new(Vec::new()),
            bot_id: Id::new(11),
            bot_name: "VivyTest".to_string(),
            app_owners: Arc::new(Vec::new()),
            started_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn dashboard_tabs_respects_music_client_presence() {
        let req = DashboardCtx {
            user: Id::new(42),
            guild: Some(Id::new(10)),
            channel: Id::new(20),
            thread_parent: None,
        };
        let without = test_ctx("", false).await;
        assert!(Music::default().dashboard_tabs(&without, &req).is_empty());

        let with = test_ctx("", true).await;
        let tabs = Music::default().dashboard_tabs(&with, &req);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].key, "music");
    }

    #[tokio::test]
    async fn generate_music_rejects_discarded_output_and_offline_sandbox_upfront() {
        let cfg = r#"
[features.sandbox]
enabled = true
socket = "/tmp/vivy-nonexistent-music-test.sock"
"#;
        let ctx = test_ctx(cfg, true).await;
        let asker = Asker {
            user: Id::new(42), // non-admin: save_to_workspace must NOT require can_admin
            guild: Some(Id::new(10)),
            channel: Id::new(20),
            message: Id::new(99),
            posted: Default::default(),
        };
        let music = Music::default();

        // `!attach && save_to_workspace.is_none()` must fail upfront before quota/API calls.
        let err = music
            .run_tool_with_pictures(
                &ctx,
                &asker,
                GENERATE_TOOL,
                &json!({ "prompt": "lofi beat", "attach": false }),
            )
            .await
            .unwrap_err();
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("save_to_workspace"), "{err:#}");
        assert_eq!(ctx.db.stats_snapshot().reads, 0);

        // `save_to_workspace` with sandbox enabled for channel but offline socket must fail
        // upfront on sandbox availability (without requiring admin and without calling Lyria 4).
        let err2 = music
            .run_tool_with_pictures(
                &ctx,
                &asker,
                GENERATE_TOOL,
                &json!({
                    "prompt": "lofi beat",
                    "save_to_workspace": "tracks/lofi.mp3",
                    "attach": false
                }),
            )
            .await
            .unwrap_err();
        assert!(is_user_error(&err2));
        assert!(
            err2.to_string().to_lowercase().contains("sandbox daemon"),
            "{err2:#}"
        );
        assert_eq!(ctx.db.stats_snapshot().reads, 0);
    }
}
