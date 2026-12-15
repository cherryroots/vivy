//! Music: Vivy composes and iteratively edits songs with Google's Lyria 4.
//!
//! Chat gets one tool, `generate_music`: she writes a musical prompt (with optional custom
//! lyrics or timestamps), optionally chains a prior `previous_track_id` (or `"latest"`) for
//! multi-turn editing/inpainting/outpainting/stem changes, or passes a purely instrumental
//! MP3/WAV reference from chat via `reference_audio`. The generated MP3 (or WAV) goes out
//! attached to her reply via [`ToolReply::files`], and its `track_id` is saved in SQLite and
//! returned in tool output so follow-up edits work seamlessly across turns.
//!
//! Needs `GEMINI_API_KEY` in `.env` (paid tier for `lyria-4`), whichever provider chats.
//! Without it the tool isn't offered.

mod store;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use chrono::{DateTime, Datelike as _, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{AudioReference, MusicRequest, ReplyFile, ToolDef, ToolReply};
use crate::core::{Asker, BotCtx, Feature, Result, Stat, user_error};
use crate::util::discord::{Message, Page, get_message, get_messages};
use crate::util::media;
use crate::util::message_links::{linked_message, parse_link};
use crate::util::{env_key, month_start};

const TOOL: &str = "generate_music";
/// In `reference_audio`: audio attached to the asker's message or the one it replies to.
const FROM_MESSAGE: &str = "message";
/// In `previous_track_id`: resolve to the most recent Lyria 4 track generated in this channel.
const LATEST_TRACK: &str = "latest";
/// How many of Vivy's neighbouring messages to inspect when replying to a multi-message answer.
const NEIGHBOURS: u16 = 4;
/// Maximum reference audio download size (50 MiB: inline base64 up to 10 MiB, Files API above).
const MAX_REFERENCE_AUDIO_BYTES: usize = 50 * 1024 * 1024;
/// Maximum lyrics characters returned in tool output so huge responses don't bloat context.
const MAX_LYRICS_CHARS: usize = 3000;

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
}

fn first_supported_audio(msg: &Message) -> Option<AudioAttachment> {
    msg.attachments.iter().find_map(|att| {
        let mime = audio_mime(att.content_type.as_deref(), &att.filename)?;
        Some(AudioAttachment {
            name: att.filename.clone(),
            url: att.url.clone(),
            mime,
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
    if let Some(att) = first_supported_audio(msg) {
        return (Some(att), true);
    }
    let mut saw_other_audio = has_any_audio_attachment(msg);
    if let Some(replied) = &msg.referenced_message {
        if let Some(att) = first_supported_audio(replied) {
            return (Some(att), true);
        }
        saw_other_audio |= has_any_audio_attachment(replied);
        if replied.author.id == ctx.bot_id {
            let before = neighbours(ctx, msg, Page::Before(replied.id)).await;
            let mut after = neighbours(ctx, msg, Page::After(replied.id)).await;
            after.reverse();
            for message in own_run(ctx, before).chain(own_run(ctx, after)) {
                if let Some(att) = first_supported_audio(&message) {
                    return (Some(att), true);
                }
                saw_other_audio |= has_any_audio_attachment(&message);
            }
        }
    }
    (None, saw_other_audio)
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

/// Downloaded reference audio ready to pass to Lyria 4.
struct LoadedAudio {
    name: String,
    mime: &'static str,
    data: Vec<u8>,
}

async fn load_reference_audio(ctx: &BotCtx, asker: &Asker, source: &str) -> Result<LoadedAudio> {
    let source = source.trim();
    let (attachment, saw_other_audio) = if source.eq_ignore_ascii_case(FROM_MESSAGE) {
        let msg = get_message(&ctx.http, asker.channel, asker.message)
            .await
            .context("reading the asker's message")?;
        find_audio_around(ctx, &msg).await
    } else if parse_link(source).is_some() {
        let msg = linked_message(ctx, asker, source).await?;
        (first_supported_audio(&msg), has_any_audio_attachment(&msg))
    } else {
        return Err(user_error(
            "`reference_audio` must be \"message\" or a Discord message link with an MP3 or WAV attachment.",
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

    let data = media::download(&att.url, MAX_REFERENCE_AUDIO_BYTES)
        .await
        .map_err(|err| {
            user_error(format!(
                "couldn't download reference audio `{}` (limit 50 MB): {err:#}",
                att.name
            ))
        })?;
    Ok(LoadedAudio {
        name: att.name,
        mime: att.mime,
        data,
    })
}

/// Tracks songs currently generating so concurrent calls cannot race past monthly caps.
#[derive(Default)]
struct InFlight {
    total: u64,
    by_user: HashMap<u64, u64>,
}

#[derive(Default)]
struct Reservations {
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

#[async_trait]
impl Feature for Music {
    fn name(&self) -> &'static str {
        "music"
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
            description: "Generate or iteratively edit a full 48 kHz stereo song (~45s–5min) with Google Lyria 4 and attach it to your reply (only when asked). \
Describe genre, instruments, BPM, key, mood, duration, and vocals (or 'instrumental only'); write in the language wanted for lyrics and include `[Verse]`/`[Chorus]` lyrics or `[0:00 - 0:20]` timestamps when helpful. Describe musical style, not real artists. \
To edit a prior Lyria 4 track (inpaint time windows/sections, extend/outpaint, change lyrics, swap stems, or remix vocals), pass `previous_track_id` (the returned `track_id` or `\"latest\"`). \
For style conditioning or arranging an uploaded instrumental MP3/WAV, pass `reference_audio` (must be purely instrumental).",
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Musical prompt (genre, instruments, BPM, mood, duration, vocals/lyrics, timestamps) or edit instructions when `previous_track_id` is set."
                    },
                    "previous_track_id": {
                        "type": "string",
                        "description": "Prior Lyria 4 `track_id` to edit across turns (or \"latest\" for the most recent track in this channel). Omit for a brand-new song."
                    },
                    "reference_audio": {
                        "type": "string",
                        "description": "Optional instrumental MP3/WAV source: \"message\" (asker's or replied-to message) or a Discord message link. Must be purely instrumental (no singing/speech)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short title used for the audio filename."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["mp3", "wav"],
                        "description": "Output format override (default mp3; wav is uncompressed and much larger)."
                    },
                    "spoiler": {
                        "type": "boolean",
                        "description": "Mark the attached audio file as a Discord spoiler (default false)."
                    }
                },
                "required": ["prompt"]
            }),
        }]
    }

    fn tool_status(&self, _tool: &str, _args: &Value) -> Option<&'static str> {
        Some("🎵 Composing song with Lyria 4, this can take a minute…")
    }

    fn dynamic_tool_status(&self, _tool: &str, args: &Value) -> Option<String> {
        let has_prev = args
            .get("previous_track_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_prev {
            return Some("🎵 Editing track with Lyria 4…".to_string());
        }
        let has_ref = args
            .get("reference_audio")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_ref {
            return Some("🎵 Composing from audio reference with Lyria 4…".to_string());
        }
        Some("🎵 Composing song with Lyria 4…".to_string())
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        _name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        let music = ctx
            .ai
            .music
            .as_ref()
            .ok_or_else(|| user_error("music generation isn't set up (no GEMINI_API_KEY)"))?;
        let settings: Settings = ctx.config.feature("music")?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| user_error("give a prompt describing the song or edit"))?
            .to_string();

        let now = Utc::now();
        let since = month_start(now);
        let reset_at = next_month_start(now);
        let user = asker.user.get();
        let ((generated, _), by_asker) = ctx
            .db
            .call(move |conn| {
                Ok((
                    store::generated_since(conn, since)?,
                    store::generated_for_since(conn, user, since)?,
                ))
            })
            .await?;
        let _reservation = self
            .reservations
            .try_reserve(&settings, generated, by_asker, user, reset_at)?;

        let previous_interaction_id = match args
            .get("previous_track_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) if raw.eq_ignore_ascii_case(LATEST_TRACK) => {
                let channel = asker.channel.get();
                let latest = ctx
                    .db
                    .call(move |conn| Ok(store::latest_in_channel(conn, channel)?))
                    .await?;
                let Some(found) = latest else {
                    return Err(user_error(
                        "there is no previous Lyria 4 track in this channel yet. Omit `previous_track_id` to generate a new song.",
                    ));
                };
                Some(found.interaction_id)
            }
            Some(id) => Some(id.to_string()),
            None => None,
        };

        let loaded_audio = match args
            .get("reference_audio")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(source) => Some(load_reference_audio(ctx, asker, source).await?),
            None => None,
        };

        let format = args
            .get("format")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| f.eq_ignore_ascii_case("mp3") || f.eq_ignore_ascii_case("wav"))
            .unwrap_or(&settings.format);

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

        let audio_ref = loaded_audio.as_ref().map(|a| AudioReference {
            name: &a.name,
            mime_type: a.mime,
            data: &a.data,
        });

        let request = MusicRequest {
            model: &settings.model,
            prompt: &prompt,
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
            bytes = track.data.len(),
            usd = track.usd,
            "generated music track"
        );

        let record = store::TrackRecord {
            guild_id: asker.guild.map(|g| g.get()),
            channel_id: asker.channel.get(),
            user_id: asker.user.get(),
            interaction_id: track.interaction_id.clone(),
            parent_interaction_id: previous_interaction_id,
            model: settings.model.clone(),
            title: title.clone(),
            prompt: prompt.clone(),
            lyrics: track.lyrics.clone(),
            usd: track.usd,
            at: Utc::now().timestamp(),
        };
        ctx.db
            .call(move |conn| Ok(store::record(conn, &record)?))
            .await?;

        let allowance = remaining_allowance_note(
            &settings,
            generated.saturating_add(1),
            by_asker.saturating_add(1),
            reset_at,
        );

        let upload_limit = ctx.upload_limit(asker.guild);
        if track.data.len() > upload_limit {
            let size_mb = track.data.len() as f64 / (1024.0 * 1024.0);
            let limit_mb = upload_limit as f64 / (1024.0 * 1024.0);
            let hint = if track.format == "wav" {
                " Try calling `generate_music` again with `format: \"mp3\"` (much smaller) or a shorter duration."
            } else {
                " Try a shorter target duration."
            };
            return Err(user_error(format!(
                "the generated {} file ({size_mb:.1} MB) is larger than this server's {limit_mb:.0} MB Discord upload limit (track_id: `{}`).{hint}{allowance}",
                track.format.to_uppercase(),
                track.interaction_id,
            )));
        }

        let name_seed = title.as_deref().unwrap_or(&prompt);
        let filename = output_filename(name_seed, &track.format, spoiler);
        let note_label = title.as_deref().unwrap_or(&prompt);
        let note = if track.interaction_id.is_empty() {
            format!("[Song you generated] {note_label}")
        } else {
            format!(
                "[Song you generated | track_id: {}] {note_label}",
                track.interaction_id
            )
        };

        let mut text = format!(
            "The song (`{filename}`, {:.1} MB) is ready and goes out attached to your answer.",
            track.data.len() as f64 / (1024.0 * 1024.0)
        );
        if !track.interaction_id.is_empty() {
            text.push_str(&format!(
                " `track_id`: `{}` (pass this in `previous_track_id` for follow-up edits).",
                track.interaction_id
            ));
        }
        text.push_str(&allowance);
        if let Some(lyrics) = &track.lyrics {
            let trimmed = crate::util::shorten(lyrics, MAX_LYRICS_CHARS);
            text.push_str(&format!("\n\nGenerated lyrics / song plan:\n{trimmed}"));
        }

        Ok(ToolReply {
            text,
            images: Vec::new(),
            files: vec![ReplyFile {
                name: filename,
                data: track.data,
                note,
            }],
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
            .call(move |conn| Ok(store::generated_since(conn, since)?))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::errors::is_user_error;
    use crate::util::discord::test_message;
    use twilight_model::channel::Attachment;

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
        let found = first_supported_audio(&msg).unwrap();
        assert_eq!(found.name, "piano.wav");
        assert_eq!(found.mime, "audio/wav");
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
                .dynamic_tool_status(TOOL, &json!({"prompt": "lofi beat"}))
                .as_deref(),
            Some("🎵 Composing song with Lyria 4…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(
                    TOOL,
                    &json!({"prompt": "add guitar solo", "previous_track_id": "latest"})
                )
                .as_deref(),
            Some("🎵 Editing track with Lyria 4…")
        );
        assert_eq!(
            feature
                .dynamic_tool_status(
                    TOOL,
                    &json!({"prompt": "remix", "reference_audio": "message"})
                )
                .as_deref(),
            Some("🎵 Composing from audio reference with Lyria 4…")
        );
    }

    #[test]
    fn remaining_allowance_note_formats_cleanly() {
        let settings = Settings {
            monthly_songs: 50,
            per_user_monthly_songs: 10,
            ..Settings::default()
        };
        let note = remaining_allowance_note(&settings, 12, 3, 1_800_000_000);
        assert_eq!(
            note,
            " Quota: 7 of 10 left for this user, 38 of 50 left overall (resets <t:1800000000:R>)."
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
}
