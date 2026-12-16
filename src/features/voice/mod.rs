//! Voice: Vivy speaks in her own voice via ElevenLabs — either posting a Discord voice
//! message, saving an MP3 directly into the sandbox `/workspace` without posting to the
//! channel (for `sandbox_run` ffmpeg mixing, video voiceovers, web pages, or `antigravity_task`),
//! or attaching an MP3 file to her reply.
//!
//! Chat gets one tool, `send_voice_message`: she writes a short script with audio tags
//! (`[whispers]`, `[laughs]`), ElevenLabs speaks it in the voice `voice_id`, and by default
//! the bot posts it as a real Discord voice message (play button and waveform bars) replying
//! to the asker. Passing `save_to_workspace` writes an MP3 into `/workspace/<path>` without
//! posting in the channel; `attach_mp3` attaches it as a regular `.mp3` on her reply.
//!
//! - `speech.rs`: the ElevenLabs request (Opus for voice messages, MP3 for files/workspace)
//! - `audio.rs`: OGG Opus, length and waveform with ffmpeg
//! - `store.rs`: what was sent, for the monthly character limit
//!
//! The key goes in .env as `ELEVENLABS_API_KEY`. Without it the tool isn't offered.
//!
//! Other features can send voice messages through the same tool (`run_tool`), so they count
//! toward the monthly limit too. They can pass two arguments the chat model isn't told
//! about: `voice`, the name of another voice from `[features.voice.voices]` (the Hunger
//! Games' Gamemaker speaks with `gamemaker`), and `reply: false` to post it on its own.

mod audio;
mod speech;
pub mod store;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use chrono::{DateTime, Datelike as _, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{ReplyFile, ToolDef, ToolReply};
use crate::core::{Asker, BotCtx, Feature, Result, Stat, user_error};
use crate::util::discord::send_raw;
use crate::util::sandbox::{SandboxClient, sanitize_rel_path, workspace_id_for};
use crate::util::search::snowflake_at;
use crate::util::{env_key, month_start};
use speech::OutputFormat;

const KEY_VAR: &str = "ELEVENLABS_API_KEY";
pub const TOOL: &str = "send_voice_message";
/// The Hunger Games' Gamemaker voice, made by Cherry with ElevenLabs Voice Design.
const GAMEMAKER_VOICE: &str = "DucUc05HgR5M3wbY6WkG";
/// Discord's flag for a voice message.
const IS_VOICE_MESSAGE: u64 = 1 << 13;

/// `[features.voice]` settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The ElevenLabs voice she speaks with.
    pub voice_id: String,
    /// Other voices by name, for other features (`gamemaker` for the Hunger Games). An
    /// empty ID turns that voice off.
    pub voices: HashMap<String, String>,
    /// "eleven_v4", or "eleven_v4_turbo" for faster and half the price.
    pub model: String,
    /// 0 to 1: lower is more expressive and varied, higher is steadier.
    pub stability: f64,
    /// 0 to 1: how closely it sticks to the voice.
    pub similarity: f64,
    /// A language code like "en" to force a language. Left out, it follows the text.
    pub language: Option<String>,
    /// The most characters a month, all voice messages together. 0 for no limit.
    pub monthly_characters: u64,
    /// The most characters in one voice message.
    pub max_characters: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            voice_id: String::new(),
            voices: HashMap::from([("gamemaker".to_string(), GAMEMAKER_VOICE.to_string())]),
            model: "eleven_v4".to_string(),
            stability: 0.5,
            similarity: 0.75,
            language: None,
            monthly_characters: 50_000,
            max_characters: 1_000,
        }
    }
}

/// The ElevenLabs key from .env, if it's set.
fn key() -> Option<String> {
    env_key(KEY_VAR)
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

/// Remaining voice character summary appended to successful tool outputs.
fn remaining_voice_note(used_after: u64, limit: u64, reset_at: i64) -> String {
    if limit == 0 {
        return String::new();
    }
    let remaining = limit.saturating_sub(used_after);
    format!(
        " Monthly voice budget: {remaining} of {limit} characters remaining (resets <t:{reset_at}:R>)."
    )
}

/// Tracks characters currently in flight to ElevenLabs so concurrent calls cannot race past
/// `monthly_characters` before the finished call is written to SQLite.
#[derive(Default)]
struct Reservations {
    gate: tokio::sync::Mutex<()>,
    in_flight: Arc<Mutex<u64>>,
}

/// Releases reserved characters when a call finishes recording, fails, or is cancelled.
struct Reservation {
    in_flight: Arc<Mutex<u64>>,
    characters: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *in_flight = in_flight.saturating_sub(self.characters);
    }
}

impl Reservations {
    /// Checks `used + in_flight + characters <= limit` (when `limit > 0`) and reserves
    /// `characters` until the returned guard is dropped.
    fn try_reserve(
        &self,
        used: u64,
        characters: u64,
        limit: u64,
        reset_at: i64,
    ) -> Result<Reservation> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = used.saturating_add(*in_flight);
        if limit > 0 && total.saturating_add(characters) > limit {
            let remaining = limit.saturating_sub(total);
            if remaining == 0 {
                return Err(user_error(format!(
                    "your voice is used up for this month ({total} of {limit} characters, 0 remaining; resets <t:{reset_at}:R>). Answer in text."
                )));
            }
            return Err(user_error(format!(
                "not enough voice budget for a {characters}-character script: {remaining} of {limit} characters remaining ({total} of {limit} used; resets <t:{reset_at}:R>). Shorten your script to at most {remaining} characters and retry, or answer in text."
            )));
        }
        *in_flight = in_flight.saturating_add(characters);
        Ok(Reservation {
            in_flight: Arc::clone(&self.in_flight),
            characters,
        })
    }
}

/// Normalizes a relative `/workspace` target path for a voice MP3, appending `.mp3` if
/// the caller omitted an `.mp3` extension.
fn normalize_workspace_mp3_path(raw: &str) -> Result<String> {
    let trimmed = raw
        .trim()
        .strip_prefix("/workspace/")
        .or_else(|| raw.trim().strip_prefix("workspace/"))
        .unwrap_or_else(|| raw.trim());
    let clean = sanitize_rel_path(trimmed).map_err(|err| user_error(err.to_string()))?;
    let mut s = clean.to_string_lossy().into_owned();
    if !s.to_ascii_lowercase().ends_with(".mp3") {
        s.push_str(".mp3");
    }
    // Re-validate after appending `.mp3` so paths right near the 240-char limit fail
    // BEFORE billing ElevenLabs characters.
    let final_clean = sanitize_rel_path(&s).map_err(|err| user_error(err.to_string()))?;
    Ok(final_clean.to_string_lossy().into_owned())
}

/// Builds a clean `.mp3` filename for Discord attachments.
fn mp3_filename(custom: Option<&str>, workspace_path: Option<&str>, script: &str) -> String {
    const MAX_SLUG_LEN: usize = 40;
    let seed = custom
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            workspace_path
                .and_then(|p| p.rsplit('/').next())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(script);
    let seed = seed
        .strip_suffix(".mp3")
        .or_else(|| seed.strip_suffix(".MP3"))
        .unwrap_or(seed);
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in seed.chars() {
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
    let base = if slug.is_empty() { "voice" } else { slug };
    format!("{base}.mp3")
}

#[derive(Default)]
pub struct Voice {
    reservations: Reservations,
}

#[async_trait]
impl Feature for Voice {
    fn name(&self) -> &'static str {
        "voice"
    }

    fn migrations(&self) -> &'static [&'static str] {
        store::MIGRATIONS
    }

    fn tools(&self) -> Vec<ToolDef> {
        if key().is_none() {
            return Vec::new();
        }
        vec![ToolDef {
            name: TOOL,
            description: "Send a Discord voice message or synthesize an MP3 in Vivy's own voice via ElevenLabs. By default, posts a Discord voice message replying to the asker (use when someone sends a voice message, asks to hear you, or a spoken reaction fits; if unavailable/over quota, answer in text). \
To use your voice as an MP3 in another tool WITHOUT posting to Discord, set `save_to_workspace` (e.g. `\"voice/narration.mp3\"`) — it saves the MP3 into `/workspace/<path>` for `sandbox_run` (ffmpeg video/music mixing, sound effects, `/work/out/page/` web pages) or `antigravity_task` (`workspace_files`). Set `attach_mp3: true` to attach a regular `.mp3` file on your reply instead of a voice bubble. \
Write `script` as spoken words: no markdown, links, emoji or lists. Steer delivery with square-bracket audio tags in plain English: [whispers], [excited], [sighs], [laughs], [yawns], [sarcastic], [sleepy, slow]. A tag lasts until the next one; separate multiple with commas; don't mix opposites. \
When posting a Discord voice message (default mode), it is your whole answer, so usually write no text with it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "script": {"type": "string", "description": "What you say, with audio tags."},
                    "save_to_workspace": {
                        "type": "string",
                        "description": "Optional relative path under `/workspace` (e.g. `\"voice/line1.mp3\"`) to save the synthesized MP3 without posting in Discord, for `sandbox_run` or `antigravity_task` (`workspace_files`)."
                    },
                    "attach_mp3": {
                        "type": "boolean",
                        "description": "Attach the synthesized MP3 as a regular `.mp3` file on your reply instead of posting a Discord voice message bubble (default false)."
                    },
                    "filename": {
                        "type": "string",
                        "description": "Optional `.mp3` filename when `attach_mp3` is true."
                    }
                },
                "required": ["script"]
            }),
        }]
    }

    fn tool_status(&self, _tool: &str, _args: &Value) -> Option<&'static str> {
        Some("🎙️ Recording a voice message…")
    }

    fn dynamic_tool_status(&self, _tool: &str, args: &Value) -> Option<String> {
        let save_ws = args
            .get("save_to_workspace")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let attach_mp3 = args
            .get("attach_mp3")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if save_ws && !attach_mp3 {
            Some("🎙️ Synthesizing voice MP3 for workspace…".to_string())
        } else if attach_mp3 {
            Some("🎙️ Recording voice MP3…".to_string())
        } else {
            Some("🎙️ Recording a voice message…".to_string())
        }
    }

    async fn run_tool(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<String> {
        Ok(self
            .run_tool_with_pictures(ctx, asker, name, args)
            .await?
            .text)
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        _name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        let key = key().ok_or_else(|| user_error("voice messages aren't set up"))?;
        let settings: Settings = ctx.config.feature("voice")?;
        let voice_id = match args.get("voice").and_then(Value::as_str) {
            Some(name) => settings.voices.get(name).map_or("", |id| id.trim()),
            None => settings.voice_id.trim(),
        };
        if voice_id.is_empty() {
            return Err(user_error(
                "voice messages aren't set up (no voice ID in config.toml)",
            ));
        }
        let voice_id = voice_id.to_string();
        let reply = args.get("reply").and_then(Value::as_bool).unwrap_or(true);
        let save_to_workspace = match args
            .get("save_to_workspace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(normalize_workspace_mp3_path(raw)?),
            None => None,
        };
        let attach_mp3 = args
            .get("attach_mp3")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let custom_filename = args
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // Validate sandbox gating and workspace availability BEFORE paying ElevenLabs characters.
        let sandbox_client = if save_to_workspace.is_some() {
            if !ctx
                .allows_async("sandbox", asker.guild, asker.channel)
                .await
            {
                return Err(user_error(
                    "couldn't save to `/workspace` because the sandbox feature is disabled in this channel or server. Use `attach_mp3: true` or omit `save_to_workspace` instead.",
                ));
            }
            let client = SandboxClient::from_bot_config(&ctx.config);
            if !client.is_configured_and_present() {
                return Err(user_error(
                    "couldn't save to `/workspace` because `vivy-sandboxd` is not running on this host. Use `attach_mp3: true` or omit `save_to_workspace` instead.",
                ));
            }
            Some(client)
        } else {
            None
        };

        let script = args
            .get("script")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| user_error("give the script to say"))?
            .to_string();
        let characters = script.chars().count();
        if characters > settings.max_characters {
            return Err(user_error(format!(
                "that's {characters} characters; a voice clip can have at most {}. Say less.",
                settings.max_characters
            )));
        }
        let now = Utc::now();
        let since = month_start(now);
        let reset_at = next_month_start(now);
        let (used, reservation) = {
            let _gate = self.reservations.gate.lock().await;
            let (_, used) = ctx
                .db
                .call(move |conn| Ok(store::used_since(conn, since)?))
                .await?;
            let reservation = self.reservations.try_reserve(
                used,
                characters as u64,
                settings.monthly_characters,
                reset_at,
            )?;
            (used, reservation)
        };

        let mp3_mode = save_to_workspace.is_some() || attach_mp3;
        let output_format = if mp3_mode {
            OutputFormat::Mp3
        } else {
            OutputFormat::Opus
        };

        let audio =
            speech::speak(&ctx.web, &key, &settings, &voice_id, &script, output_format).await?;
        // ElevenLabs bills when TTS succeeds, so record the characters right away (under a
        // temporary ID) before ffmpeg, workspace write, or Discord upload can fail.
        let pending_id = snowflake_at(Utc::now()) + fastrand::u64(..1 << 22);
        let sent = store::Sent {
            message_id: pending_id,
            guild_id: asker.guild.map(|g| g.get()),
            channel_id: asker.channel.get(),
            user_id: asker.user.get(),
            characters,
            seconds: 0.0,
            at: Utc::now().timestamp(),
        };
        {
            let _gate = self.reservations.gate.lock().await;
            ctx.db
                .call(move |conn| Ok(store::record(conn, &sent)?))
                .await?;
            drop(reservation);
        }

        let budget = remaining_voice_note(
            used.saturating_add(characters as u64),
            settings.monthly_characters,
            reset_at,
        );

        if mp3_mode {
            let seconds = match audio::duration_secs(&audio).await {
                Ok(s) => s,
                Err(err) => {
                    warn!("couldn't measure voice MP3 duration: {err:#}");
                    0.0
                }
            };
            if seconds > 0.0
                && let Err(err) = ctx
                    .db
                    .call(move |conn| {
                        Ok(store::update_sent(conn, pending_id, pending_id, seconds)?)
                    })
                    .await
            {
                warn!("couldn't update voice MP3 duration record: {err:#}");
            }

            let mut parts = Vec::new();
            let kb = audio.len() as f64 / 1024.0;
            let dur_label = if seconds > 0.0 {
                format!("{seconds:.1}s, {kb:.1} KB")
            } else {
                format!("{kb:.1} KB")
            };

            if let (Some(client), Some(rel_path)) = (&sandbox_client, save_to_workspace.as_deref())
            {
                let ws_id = workspace_id_for(asker.guild.map(|g| g.get()), asker.user.get());
                client
                    .write_workspace_file(&ws_id, rel_path, &audio)
                    .await
                    .map_err(|err| {
                        user_error(format!(
                            "synthesized the MP3 ({dur_label}), but failed to write `/workspace/{rel_path}`: {err:#}"
                        ))
                    })?;
                info!(
                    channel = %asker.channel,
                    workspace = %ws_id,
                    path = %rel_path,
                    seconds,
                    characters,
                    "saved voice MP3 to sandbox workspace"
                );
                let channel_note = if attach_mp3 {
                    ""
                } else {
                    " (not posted to Discord)"
                };
                parts.push(format!(
                    "Saved voice MP3 ({dur_label}) to `/workspace/{rel_path}`{channel_note}. Use `/workspace/{rel_path}` in `sandbox_run` (ffmpeg/mixing/pages) or pass `workspace_files: [\"{rel_path}\"]` to `antigravity_task`."
                ));
            }

            let mut files = Vec::new();
            if attach_mp3 {
                let upload_limit = ctx.upload_limit(asker.guild);
                if audio.len() > upload_limit {
                    return Err(user_error(format!(
                        "the voice MP3 ({:.1} MB) exceeds this server's {:.0} MB upload limit.",
                        audio.len() as f64 / (1024.0 * 1024.0),
                        upload_limit as f64 / (1024.0 * 1024.0),
                    )));
                }
                let filename = mp3_filename(custom_filename, save_to_workspace.as_deref(), &script);
                info!(
                    channel = %asker.channel,
                    filename = %filename,
                    seconds,
                    characters,
                    "attaching voice MP3 to reply"
                );
                parts.push(format!(
                    "Voice MP3 (`{filename}`, {dur_label}) goes out attached to your answer."
                ));
                files.push(ReplyFile {
                    name: filename,
                    data: audio,
                    note: format!("[Voice MP3] {script}"),
                });
            }

            return Ok(ToolReply {
                text: format!("{}{budget}", parts.join(" ")),
                images: Vec::new(),
                files,
                opened: Vec::new(),
            });
        }

        let clip = audio::prepare(&audio).await?;
        let mut payload = json!({
            "flags": IS_VOICE_MESSAGE,
            "attachments": [{
                "id": 0,
                "filename": "voice-message.ogg",
                "duration_secs": clip.seconds,
                "waveform": BASE64_STANDARD.encode(&clip.waveform),
            }],
            "allowed_mentions": {"parse": [], "replied_user": true},
        });
        if reply {
            payload["message_reference"] = json!({
                "message_id": asker.message.get(),
                "channel_id": asker.channel.get(),
                "fail_if_not_exists": false,
            });
        }
        let file = ("voice-message.ogg".to_string(), clip.ogg);
        let message = send_raw(&ctx.http, asker.channel, &payload, &[file])
            .await
            .context("sending the voice message")?;
        info!(channel = %asker.channel, seconds = clip.seconds, characters, "sent a voice message");
        asker
            .posted
            .add(message.id, format!("[Voice message] {script}"));

        let message_id = message.id.get();
        let seconds = clip.seconds;
        if let Err(err) = ctx
            .db
            .call(move |conn| Ok(store::update_sent(conn, pending_id, message_id, seconds)?))
            .await
        {
            warn!("couldn't update voice message record: {err:#}");
        }
        Ok(format!(
            "Your voice message is sent ({:.1} seconds). It is your answer: write no text after it, unless something can only be shown in writing (a link, code).{budget}",
            clip.seconds
        )
        .into())
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        if key().is_none() {
            return Ok(Vec::new());
        }
        let settings: Settings = ctx.config.feature("voice")?;
        let since = month_start(Utc::now());
        let (sent, used) = ctx
            .db
            .call(move |conn| Ok(store::used_since(conn, since)?))
            .await?;
        let characters = match settings.monthly_characters {
            0 => used.to_string(),
            limit => format!("{used} / {limit}"),
        };
        Ok(vec![
            Stat::new("Sent this month", sent),
            Stat::new("Characters", characters),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_have_defaults() {
        let settings = Settings::default();
        assert_eq!(settings.model, "eleven_v4");
        assert!(settings.voice_id.is_empty());
        assert_eq!(settings.voices["gamemaker"], GAMEMAKER_VOICE);
    }

    #[test]
    fn reservations_block_concurrent_overspend_and_release_on_drop() {
        let reservations = Reservations::default();
        let reset = 1_796_083_200;
        // 20 already recorded in SQLite, monthly limit 100.
        let first = reservations.try_reserve(20, 50, 100, reset).unwrap();
        // 20 + 50 in flight + 40 would exceed 100; 30 characters remain.
        let err = reservations.try_reserve(20, 40, 100, reset).err().unwrap();
        let msg = err.to_string();
        assert!(msg.contains("70 of 100"), "{msg}");
        assert!(msg.contains("30 of 100 characters remaining"), "{msg}");
        assert!(msg.contains("<t:1796083200:R>"), "{msg}");
        // 20 + 50 + 30 fits exactly.
        let second = reservations.try_reserve(20, 30, 100, reset).unwrap();
        let exhausted = reservations.try_reserve(20, 1, 100, reset).err().unwrap();
        assert!(exhausted.to_string().contains("0 remaining"));
        assert!(exhausted.to_string().contains("<t:1796083200:R>"));

        // Dropping the first guard (e.g. TTS failed or cancelled) frees its 50 chars.
        drop(first);
        let third = reservations.try_reserve(20, 50, 100, reset).unwrap();
        drop(second);
        drop(third);
        assert_eq!(*reservations.in_flight.lock().unwrap(), 0);
    }

    #[test]
    fn reservations_allow_unlimited_when_limit_is_zero() {
        let reservations = Reservations::default();
        let guard = reservations.try_reserve(100_000, 50_000, 0, 0).unwrap();
        assert_eq!(*reservations.in_flight.lock().unwrap(), 50_000);
        drop(guard);
        assert_eq!(*reservations.in_flight.lock().unwrap(), 0);
    }

    #[test]
    fn voice_remaining_note_and_next_month_rollover() {
        let dec = DateTime::parse_from_rfc3339("2026-12-31T23:59:59Z")
            .unwrap()
            .with_timezone(&Utc);
        let jan = DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(next_month_start(dec), jan);

        let note = remaining_voice_note(12_000, 50_000, jan);
        assert!(
            note.contains("38000 of 50000 characters remaining"),
            "{note}"
        );
        assert!(note.contains(&format!("<t:{jan}:R>")), "{note}");
        assert_eq!(remaining_voice_note(12_000, 0, jan), "");
    }

    #[test]
    fn normalizes_workspace_mp3_paths_and_blocks_traversal() {
        assert_eq!(
            normalize_workspace_mp3_path("voice/intro").unwrap(),
            "voice/intro.mp3"
        );
        assert_eq!(
            normalize_workspace_mp3_path("/workspace/audio/line1.mp3").unwrap(),
            "audio/line1.mp3"
        );
        assert_eq!(
            normalize_workspace_mp3_path("workspace/clip.MP3").unwrap(),
            "clip.MP3"
        );
        assert!(normalize_workspace_mp3_path("../escape.mp3").is_err());
        assert!(normalize_workspace_mp3_path("/etc/passwd").is_err());
    }

    #[test]
    fn builds_mp3_attachment_filenames() {
        assert_eq!(
            mp3_filename(Some("Narrator Intro"), None, "hello"),
            "narrator-intro.mp3"
        );
        assert_eq!(
            mp3_filename(None, Some("voice/scene_1.mp3"), "hello"),
            "scene-1.mp3"
        );
        assert_eq!(
            mp3_filename(None, None, "[laughs] Good night!"),
            "laughs-good-night.mp3"
        );
        assert_eq!(mp3_filename(None, None, "🎵"), "voice.mp3");
    }

    #[test]
    fn dynamic_tool_status_reflects_delivery_mode() {
        let voice = Voice::default();
        assert_eq!(
            voice
                .dynamic_tool_status(TOOL, &json!({"script": "hi"}))
                .as_deref(),
            Some("🎙️ Recording a voice message…")
        );
        assert_eq!(
            voice
                .dynamic_tool_status(
                    TOOL,
                    &json!({"script": "hi", "save_to_workspace": "voice/a.mp3"})
                )
                .as_deref(),
            Some("🎙️ Synthesizing voice MP3 for workspace…")
        );
        assert_eq!(
            voice
                .dynamic_tool_status(TOOL, &json!({"script": "hi", "attach_mp3": true}))
                .as_deref(),
            Some("🎙️ Recording voice MP3…")
        );
    }
}
