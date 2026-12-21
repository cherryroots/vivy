//! Right-click `Apps → Media Studio` quick actions on any message with video, GIF,
//! audio/voice notes, or images.
//!
//! Opens an ephemeral Discord Components V2 menu tailored to the message's attachments:
//! - Video / GIF: `Make GIF`, `GIF + Caption…`, `Trim / Speed…`, `Mute`, `Transcribe`
//! - Audio / Voice note: `Transcribe`, `1.5× Speed`, `2× Speed`, `Edit Audio…`
//! - Images: `Meme Caption…`, `Rotate 90°`, `Flip`, `Grayscale`, plus `Collage` when 2+ images
//!
//! All media transformations run directly via `scripts/media_studio.py` inside the offline
//! VPS sandbox (with local fallback in dev) at $0 AI cost, returning an ephemeral preview
//! with `Share to Channel`, `Tweak / Re-edit`, and `Menu` controls. `Transcribe` uses the
//! configured audio-capable AI provider (job `"transcribe"`) and includes a one-click
//! `Share to Channel` button.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use serde_json::{Value, json};
use tracing::{info, warn};
use twilight_model::channel::message::component::{
    ButtonStyle, Component, FileDisplay, UnfurledMediaItem,
};

use super::{
    MAX_TOTAL_INPUT_BYTES, MediaOp, ProcessedMedia, Settings, download_discord_cdn,
    execute_edit_media_for_inputs, execute_edit_media_for_sources, message_media_urls,
    validate_edit_media_params,
};
use crate::ai::{
    ChatRequest, Input, ModelFile, Part, Role, ToolCall, ToolReply, ToolRunner, Turn, complete,
};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, ModalInteraction, Respond as _, Response,
    Result, user_error,
};
use crate::util::count;
use crate::util::discord::{
    ChannelId, Draft, GuildId, Message, MessageId, Modal, TextBox, UserId, button, buttons, emoji,
    get_message, menu, menu_option, menu_row, message_link, no_pings, v2_container, v2_media,
    v2_separator, v2_text,
};
use crate::util::mujoco::Runner;
use crate::util::shorten;
use crate::util::split::{DISCORD_LIMIT, split_message};

const ACCENT: u32 = 0x2bc4b4;
const MAX_AUDIO_TRANSCRIBE_BYTES: usize = 20 * 1024 * 1024;
const MAX_CACHED_TRANSCRIPTS: usize = 64;
const MAX_CACHED_EDITS: usize = 16;
const MAX_CACHED_EDIT_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const MAX_CACHED_MEDIA_META: usize = 128;

const TRANSCRIBE_SYSTEM: &str = "\
You transcribe spoken audio from a Discord voice message, audio clip, or video cleanly and accurately.
- Return the verbatim transcript in the spoken language (with light punctuation and paragraph breaks for readability).
- If there are multiple distinct speakers, separate them cleanly with line breaks.
- If the audio is music, sound effects, or has no clear speech, briefly say what is heard.
- Do not add preambles like \"Here is the transcript:\" — output only the transcript itself.";

const TRANSCRIBE_CUES_SYSTEM: &str = "\
You transcribe spoken audio into timestamped subtitle cues for a video.
Return ONLY a valid JSON array (no markdown fences, no commentary) of objects:
[{\"start\": 0.0, \"end\": 2.4, \"text\": \"Short readable caption line\"}]
Rules:
- Keep each cue 1 to 2 short lines (roughly 2-5 seconds each, <= 80 characters).
- Timestamps are seconds from 0.0 and must satisfy 0.0 <= start < end.
- Maximum 200 cues. If there is no speech, return [].";

struct CachedTranscript {
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    text: String,
    shared: bool,
    seq: u64,
}

#[derive(Default)]
struct TranscriptCache {
    entries: HashMap<u32, CachedTranscript>,
    next_seq: u64,
}

impl TranscriptCache {
    fn insert(
        &mut self,
        user_id: UserId,
        channel_id: ChannelId,
        target_message: MessageId,
        text: String,
    ) -> u32 {
        while self.entries.len() >= MAX_CACHED_TRANSCRIPTS {
            let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k)
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        let token = loop {
            let candidate = fastrand::u32(1..=u32::MAX);
            if !self.entries.contains_key(&candidate) {
                break candidate;
            }
        };
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(
            token,
            CachedTranscript {
                user_id,
                channel_id,
                target_message,
                text,
                shared: false,
                seq,
            },
        );
        token
    }
}

static TRANSCRIPTS: LazyLock<Mutex<TranscriptCache>> =
    LazyLock::new(|| Mutex::new(TranscriptCache::default()));

/// Completed media edit held briefly in memory so the user can preview it ephemerally,
/// tweak parameters, or share it to the channel with one click.
struct CachedEdit {
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    op: MediaOp,
    out_name: String,
    data: Arc<Vec<u8>>,
    last_inputs: HashMap<String, String>,
    tweakable: bool,
    shared: bool,
    saved_ws_path: Option<String>,
    seq: u64,
}

#[derive(Default)]
struct EditCache {
    entries: HashMap<u32, CachedEdit>,
    total_bytes: usize,
    next_seq: u64,
}

impl EditCache {
    #[allow(clippy::too_many_arguments)]
    fn insert(
        &mut self,
        user_id: UserId,
        channel_id: ChannelId,
        target_message: MessageId,
        op: MediaOp,
        out_name: String,
        data: Arc<Vec<u8>>,
        last_inputs: HashMap<String, String>,
        tweakable: bool,
    ) -> u32 {
        let new_bytes = data.len();
        while self.entries.len() >= MAX_CACHED_EDITS
            || (!self.entries.is_empty()
                && self.total_bytes.saturating_add(new_bytes) > MAX_CACHED_EDIT_TOTAL_BYTES)
        {
            let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
            }
        }
        let token = loop {
            let candidate = fastrand::u32(1..=u32::MAX);
            if !self.entries.contains_key(&candidate) {
                break candidate;
            }
        };
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
        self.entries.insert(
            token,
            CachedEdit {
                user_id,
                channel_id,
                target_message,
                op,
                out_name,
                data,
                last_inputs,
                tweakable,
                shared: false,
                saved_ws_path: None,
                seq,
            },
        );
        token
    }
}

static EDITS: LazyLock<Mutex<EditCache>> = LazyLock::new(|| Mutex::new(EditCache::default()));

/// Bounded FIFO cache of per-message clip duration (in seconds) so opening a modal can
/// pre-fill smart defaults without waiting on a Discord REST round-trip.
#[derive(Default)]
struct MediaMetaCache {
    entries: HashMap<u64, (Option<f64>, u64)>,
    next_seq: u64,
}

impl MediaMetaCache {
    fn remember(&mut self, msg_id: u64, duration_secs: Option<f64>) {
        if self.entries.len() >= MAX_CACHED_MEDIA_META
            && !self.entries.contains_key(&msg_id)
            && let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, seq))| *seq)
                .map(|(k, _)| k)
        {
            self.entries.remove(&oldest_key);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(msg_id, (duration_secs, seq));
    }

    fn duration(&self, msg_id: u64) -> Option<f64> {
        self.entries.get(&msg_id).and_then(|(d, _)| *d)
    }
}

static MEDIA_META: LazyLock<Mutex<MediaMetaCache>> =
    LazyLock::new(|| Mutex::new(MediaMetaCache::default()));

fn remember_media_meta(msg_id: u64, duration_secs: Option<f64>) {
    let mut cache = MEDIA_META.lock().unwrap_or_else(|e| e.into_inner());
    cache.remember(msg_id, duration_secs);
}

fn cached_clip_duration(msg_id: u64) -> Option<f64> {
    let cache = MEDIA_META.lock().unwrap_or_else(|e| e.into_inner());
    cache.duration(msg_id)
}

/// "Media Studio" right-click Apps command on a message.
pub fn media_studio_app() -> Command {
    Command::message("Media Studio", |ctx| Box::pin(open_menu(ctx)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    MakeGif(u64),
    GifCaptionModal(u64),
    VideoEditModal(u64),
    MuteVideo(u64),
    ExtractAudio(u64),
    Transcribe(u64),
    ReadAloud(u64),
    AudioSpeed15(u64),
    AudioSpeed20(u64),
    AudioEditModal(u64),
    AudioVisualizer(u64),
    AudioDspMenu(u64),
    AutoSubtitles(u64),
    ImageCaptionModal(u64),
    Rotate90(u64),
    FlipH(u64),
    Grayscale(u64),
    Collage(u64),
    ShareTranscript(u32),
    ShareEdit(u32),
    SaveEditWorkspace(u32),
    TweakEdit(u32),
    BackToMenu(u64),
}

impl AppAction {
    pub fn custom_id(self) -> String {
        match self {
            Self::MakeGif(m) => format!("media_studio:gif:{m}"),
            Self::GifCaptionModal(m) => format!("media_studio:gif_cap:{m}"),
            Self::VideoEditModal(m) => format!("media_studio:vid_edit:{m}"),
            Self::MuteVideo(m) => format!("media_studio:mute:{m}"),
            Self::ExtractAudio(m) => format!("media_studio:ext_aud:{m}"),
            Self::Transcribe(m) => format!("media_studio:tx:{m}"),
            Self::ReadAloud(m) => format!("media_studio:tts:{m}"),
            Self::AudioSpeed15(m) => format!("media_studio:aud15:{m}"),
            Self::AudioSpeed20(m) => format!("media_studio:aud20:{m}"),
            Self::AudioEditModal(m) => format!("media_studio:aud_edit:{m}"),
            Self::AudioVisualizer(m) => format!("media_studio:aud_vis:{m}"),
            Self::AudioDspMenu(m) => format!("media_studio:aud_dsp:{m}"),
            Self::AutoSubtitles(m) => format!("media_studio:sub:{m}"),
            Self::ImageCaptionModal(m) => format!("media_studio:img_cap:{m}"),
            Self::Rotate90(m) => format!("media_studio:rot90:{m}"),
            Self::FlipH(m) => format!("media_studio:flip_h:{m}"),
            Self::Grayscale(m) => format!("media_studio:gray:{m}"),
            Self::Collage(m) => format!("media_studio:collage:{m}"),
            Self::ShareTranscript(tok) => format!("media_studio:share_tx:{tok}"),
            Self::ShareEdit(tok) => format!("media_studio:share_ed:{tok}"),
            Self::SaveEditWorkspace(tok) => format!("media_studio:ws_ed:{tok}"),
            Self::TweakEdit(tok) => format!("media_studio:tweak_ed:{tok}"),
            Self::BackToMenu(m) => format!("media_studio:menu:{m}"),
        }
    }

    pub fn parse(action: &str) -> Option<Self> {
        let (kind, raw_id) = action.split_once(':')?;
        if kind == "share_tx" {
            return Some(Self::ShareTranscript(raw_id.parse().ok()?));
        }
        if kind == "share_ed" {
            return Some(Self::ShareEdit(raw_id.parse().ok()?));
        }
        if kind == "ws_ed" {
            return Some(Self::SaveEditWorkspace(raw_id.parse().ok()?));
        }
        if kind == "tweak_ed" {
            return Some(Self::TweakEdit(raw_id.parse().ok()?));
        }
        let msg_id = raw_id.parse::<u64>().ok().filter(|&id| id > 0)?;
        match kind {
            "gif" => Some(Self::MakeGif(msg_id)),
            "gif_cap" => Some(Self::GifCaptionModal(msg_id)),
            "vid_edit" => Some(Self::VideoEditModal(msg_id)),
            "mute" => Some(Self::MuteVideo(msg_id)),
            "ext_aud" => Some(Self::ExtractAudio(msg_id)),
            "tx" => Some(Self::Transcribe(msg_id)),
            "tts" => Some(Self::ReadAloud(msg_id)),
            "aud15" => Some(Self::AudioSpeed15(msg_id)),
            "aud20" => Some(Self::AudioSpeed20(msg_id)),
            "aud_edit" => Some(Self::AudioEditModal(msg_id)),
            "aud_vis" => Some(Self::AudioVisualizer(msg_id)),
            "aud_dsp" => Some(Self::AudioDspMenu(msg_id)),
            "sub" => Some(Self::AutoSubtitles(msg_id)),
            "img_cap" => Some(Self::ImageCaptionModal(msg_id)),
            "rot90" => Some(Self::Rotate90(msg_id)),
            "flip_h" => Some(Self::FlipH(msg_id)),
            "gray" => Some(Self::Grayscale(msg_id)),
            "collage" => Some(Self::Collage(msg_id)),
            "menu" => Some(Self::BackToMenu(msg_id)),
            _ => None,
        }
    }
}

/// Concise attachment metadata surfaced in the Media Studio menu card.
#[derive(Debug, Clone, PartialEq)]
struct MediaSummary {
    filename: String,
    width: Option<u64>,
    height: Option<u64>,
    size_bytes: u64,
    duration_secs: Option<f64>,
}

impl MediaSummary {
    fn format_line(&self) -> String {
        let mut parts = vec![format!("`{}`", shorten(&self.filename, 48))];
        if let (Some(w), Some(h)) = (self.width, self.height)
            && w > 0
            && h > 0
        {
            parts.push(format!("{w}×{h}"));
        }
        if let Some(secs) = self.duration_secs
            && secs.is_finite()
            && secs > 0.0
        {
            parts.push(format_mm_ss(secs));
        }
        if self.size_bytes > 0 {
            parts.push(format_human_bytes(self.size_bytes));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, PartialEq)]
struct DetectedMedia {
    videos: usize,
    has_real_video: bool,
    audio: usize,
    can_transcribe: bool,
    images: usize,
    has_text: bool,
    items: Vec<MediaSummary>,
    primary_duration_secs: Option<f64>,
}

impl DetectedMedia {
    fn from_message(msg: &Message) -> Self {
        let video_urls = message_media_urls(msg, MediaOp::VideoToGif);
        let audio_urls = message_media_urls(msg, MediaOp::EditAudio);
        let image_urls = message_media_urls(msg, MediaOp::EditImage);
        let video_set: HashSet<&str> = video_urls.iter().map(|(u, _)| u.as_str()).collect();
        let has_real_video = video_urls
            .iter()
            .any(|(_, ext)| !ext.eq_ignore_ascii_case("gif"));
        // Exclude animated GIFs already counted under video/GIF so a single `.gif` never
        // double-renders both Video and Image rows.
        let still_images = image_urls
            .iter()
            .filter(|(u, ext)| !ext.eq_ignore_ascii_case("gif") && !video_set.contains(u.as_str()))
            .count();
        // Count audio-only clips separately from videos (since EditAudio also accepts videos for
        // track extraction), while tracking whether any transcribable audio/video source exists.
        let dedicated_audio = audio_urls
            .iter()
            .filter(|(u, _)| !video_set.contains(u.as_str()))
            .count();

        let all_urls: HashSet<&str> = video_urls
            .iter()
            .chain(audio_urls.iter())
            .chain(image_urls.iter())
            .map(|(u, _)| u.as_str())
            .collect();

        let mut items = Vec::new();
        let mut primary_duration_secs = None;
        for att in &msg.attachments {
            if !all_urls.contains(att.url.as_str()) {
                continue;
            }
            let dur = att.duration_secs.filter(|d| d.is_finite() && *d > 0.0);
            if primary_duration_secs.is_none() && dur.is_some() {
                primary_duration_secs = dur;
            }
            items.push(MediaSummary {
                filename: att.filename.clone(),
                width: att.width,
                height: att.height,
                size_bytes: att.size,
                duration_secs: dur,
            });
        }

        Self {
            videos: video_urls.len(),
            has_real_video,
            audio: dedicated_audio,
            can_transcribe: !audio_urls.is_empty(),
            images: still_images,
            has_text: !msg.content.trim().is_empty(),
            items,
            primary_duration_secs,
        }
    }

    fn is_empty(&self) -> bool {
        self.videos == 0 && self.audio == 0 && self.images == 0
    }
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_mm_ss(secs: f64) -> String {
    let total = secs.round().max(0.0) as u64;
    let mins = total / 60;
    let rem = total % 60;
    format!("{mins}:{rem:02}")
}

fn format_duration_default(secs: f64) -> String {
    let rounded = (secs * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("{}", rounded.round() as u64)
    } else {
        format!("{rounded:.1}")
    }
}

async fn open_menu(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let msg = ctx
        .target_message()
        .context("Media Studio used without a target message")?
        .clone();
    let detected = DetectedMedia::from_message(&msg);
    let settings: Settings = ctx.bot.config.feature("media_studio")?;
    let sandbox_allowed = ctx
        .bot
        .allows_async("sandbox", ctx.guild_id(), ctx.channel_id())
        .await;
    if detected.is_empty() && !(detected.has_text && sandbox_allowed) {
        return Err(user_error(
            "This message has no video, GIF, audio/voice note, or image attachment for Media Studio.",
        ));
    }
    remember_media_meta(msg.id.get(), detected.primary_duration_secs);
    let card = build_menu_card(
        msg.id.get(),
        &detected,
        settings.use_sandbox,
        sandbox_allowed,
    );
    ctx.send(card).await?;
    Ok(())
}

fn build_menu_card(
    msg_id: u64,
    detected: &DetectedMedia,
    use_sandbox: bool,
    sandbox_allowed: bool,
) -> Draft {
    let mut kinds = Vec::new();
    if detected.videos > 0 {
        let label = if detected.has_real_video {
            "video/GIF"
        } else {
            "GIF"
        };
        kinds.push(format!("🎬 {}", count(detected.videos, label)));
    }
    if detected.audio > 0 {
        kinds.push(format!("🎵 {}", count(detected.audio, "audio clip")));
    }
    if detected.images > 0 {
        kinds.push(format!("🖼️ {}", count(detected.images, "image")));
    }
    if kinds.is_empty() && detected.has_text {
        kinds.push("💬 text message".to_string());
    }

    let mut meta_lines = Vec::new();
    for item in detected.items.iter().take(3) {
        meta_lines.push(format!("• {}", item.format_line()));
    }
    if detected.items.len() > 3 {
        meta_lines.push(format!("• +{} more", detected.items.len() - 3));
    }
    let meta_block = if meta_lines.is_empty() {
        String::new()
    } else {
        format!("\n{}", meta_lines.join("\n"))
    };

    let runner_label = if use_sandbox {
        "gVisor sandbox"
    } else {
        "local runner"
    };
    let header = format!(
        "## 🎬 Media Studio\n\
         Detected {} on that message — pick a quick action below.{meta_block}\n\
         -# Edits run in the {runner_label} ($0 AI cost) with a private preview before sharing. Transcribe replies privately with a Share button.",
        kinds.join(" · "),
    );

    let mut children = vec![v2_text(header), v2_separator()];

    if detected.videos > 0 {
        let mut video_row = vec![
            button(
                AppAction::MakeGif(msg_id).custom_id(),
                "Make GIF",
                ButtonStyle::Primary,
            )
            .emoji(emoji("🎞️")),
            button(
                AppAction::GifCaptionModal(msg_id).custom_id(),
                "GIF + Caption…",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("💬")),
            button(
                AppAction::VideoEditModal(msg_id).custom_id(),
                "Trim / Speed…",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("✂️")),
        ];
        if detected.has_real_video {
            video_row.push(
                button(
                    AppAction::MuteVideo(msg_id).custom_id(),
                    "Mute",
                    ButtonStyle::Secondary,
                )
                .emoji(emoji("🔇")),
            );
            if detected.can_transcribe && detected.audio == 0 {
                video_row.push(
                    button(
                        AppAction::Transcribe(msg_id).custom_id(),
                        "Transcribe",
                        ButtonStyle::Success,
                    )
                    .emoji(emoji("📝")),
                );
            } else {
                video_row.push(
                    button(
                        AppAction::ExtractAudio(msg_id).custom_id(),
                        "Extract MP3",
                        ButtonStyle::Secondary,
                    )
                    .emoji(emoji("🎵")),
                );
            }
        }
        children.push(buttons(video_row));
        if detected.has_real_video && detected.can_transcribe {
            let mut video_row2 = Vec::new();
            if detected.audio == 0 {
                video_row2.push(
                    button(
                        AppAction::ExtractAudio(msg_id).custom_id(),
                        "Extract MP3",
                        ButtonStyle::Secondary,
                    )
                    .emoji(emoji("🎵")),
                );
            }
            video_row2.push(
                button(
                    AppAction::AutoSubtitles(msg_id).custom_id(),
                    "Auto-Subtitles",
                    ButtonStyle::Secondary,
                )
                .emoji(emoji("💬")),
            );
            children.push(buttons(video_row2));
        }
    }

    if detected.audio > 0 {
        let mut audio_row = Vec::new();
        if detected.can_transcribe {
            audio_row.push(
                button(
                    AppAction::Transcribe(msg_id).custom_id(),
                    "Transcribe",
                    ButtonStyle::Primary,
                )
                .emoji(emoji("📝")),
            );
        }
        audio_row.extend([
            button(
                AppAction::AudioSpeed15(msg_id).custom_id(),
                "1.5× Speed",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("⏩")),
            button(
                AppAction::AudioSpeed20(msg_id).custom_id(),
                "2× Speed",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("⚡")),
            button(
                AppAction::AudioEditModal(msg_id).custom_id(),
                "Edit Audio…",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🎚️")),
            button(
                AppAction::AudioVisualizer(msg_id).custom_id(),
                "Visualizer",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🌊")),
        ]);
        children.push(buttons(audio_row));

        let dsp_options = [
            menu_option("Normalize (-14 LUFS)", "normalize")
                .description("Balanced loudness normalization")
                .emoji(emoji("📏")),
            menu_option("Voice Clean", "voice_clean")
                .description("High-pass, denoise & vocal compression")
                .emoji(emoji("🎙️")),
            menu_option("Bass Boost", "bass_boost")
                .description("Punchy low-end EQ + limiter")
                .emoji(emoji("🔊")),
            menu_option("Reverb", "reverb")
                .description("Spacious hall echo")
                .emoji(emoji("🏛️")),
            menu_option("Nightcore (1.25×)", "nightcore")
                .description("Higher pitch & faster tempo")
                .emoji(emoji("⚡")),
            menu_option("Slowed + Reverb (0.82×)", "slowed_reverb")
                .description("Dreamy slowed down mood")
                .emoji(emoji("🌙")),
        ];
        children.push(menu_row(
            menu(AppAction::AudioDspMenu(msg_id).custom_id(), dsp_options)
                .placeholder("🎛️ Audio DSP Presets…"),
        ));
    }

    if detected.images > 0 {
        let mut row = vec![
            button(
                AppAction::ImageCaptionModal(msg_id).custom_id(),
                "Meme Caption…",
                ButtonStyle::Primary,
            )
            .emoji(emoji("💬")),
            button(
                AppAction::Rotate90(msg_id).custom_id(),
                "Rotate 90°",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🔄")),
            button(
                AppAction::FlipH(msg_id).custom_id(),
                "Flip",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🪞")),
            button(
                AppAction::Grayscale(msg_id).custom_id(),
                "Grayscale",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🖤")),
        ];
        if detected.images >= 2 {
            row.push(
                button(
                    AppAction::Collage(msg_id).custom_id(),
                    "Collage",
                    ButtonStyle::Success,
                )
                .emoji(emoji("🧩")),
            );
        }
        children.push(buttons(row));
    }

    if detected.is_empty() && detected.has_text && sandbox_allowed {
        children.push(buttons([button(
            AppAction::ReadAloud(msg_id).custom_id(),
            "Read Aloud (Kokoro TTS)",
            ButtonStyle::Primary,
        )
        .emoji(emoji("🗣️"))]));
    }

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT), children)])
        .allowed_mentions(no_pings())
}

fn status_card(title: &str, body: &str) -> Draft {
    let text = crate::util::shorten(&format!("## {title}\n{body}"), 3900);
    Draft::new()
        .v2()
        .ephemeral()
        .remove_all_files()
        .components(vec![v2_container(Some(ACCENT), vec![v2_text(text)])])
        .allowed_mentions(no_pings())
}

fn error_card(title: &str, body: &str, msg_id: u64) -> Draft {
    let back_btn = button(
        AppAction::BackToMenu(msg_id).custom_id(),
        "Menu",
        ButtonStyle::Secondary,
    )
    .emoji(emoji("↩️"));
    let text = crate::util::shorten(&format!("## {title}\n{body}"), 3900);
    Draft::new()
        .v2()
        .ephemeral()
        .remove_all_files()
        .components(vec![v2_container(
            Some(ACCENT),
            vec![v2_text(text), v2_separator(), buttons([back_btn])],
        )])
        .allowed_mentions(no_pings())
}

fn preview_media_component(out_name: &str) -> Component {
    let lower = out_name.to_ascii_lowercase();
    if lower.ends_with(".mp3") || lower.ends_with(".ogg") || lower.ends_with(".wav") {
        Component::File(FileDisplay {
            id: None,
            file: UnfurledMediaItem {
                url: format!("attachment://{out_name}"),
                proxy_url: None,
                height: None,
                width: None,
                content_type: None,
            },
            spoiler: None,
        })
    } else {
        v2_media(out_name, Some(format!("Media Studio preview ({out_name})")))
    }
}

#[allow(clippy::too_many_arguments)]
fn preview_card(
    msg_id: u64,
    token: u32,
    out_name: &str,
    byte_len: usize,
    attach_data: Option<&[u8]>,
    shared: bool,
    tweakable: bool,
    can_save_workspace: bool,
    saved_ws_path: Option<&str>,
) -> Draft {
    let size_label = format_human_bytes(byte_len as u64);
    let ws_line = saved_ws_path
        .map(|p| format!("\n-# 💾 Saved to `{p}`"))
        .unwrap_or_default();
    let header = if shared {
        format!(
            "## ✅ Shared to Channel\n`{out_name}` · {size_label}{ws_line}\n-# Posted publicly to this channel."
        )
    } else {
        format!(
            "## 🎬 Preview Ready\n`{out_name}` · {size_label}{ws_line}\n-# Only you can see this preview. Share it to the channel or return to the menu."
        )
    };

    let share_btn = if shared {
        button(
            AppAction::ShareEdit(token).custom_id(),
            "Shared to Channel",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("✅"))
        .disabled(true)
    } else {
        button(
            AppAction::ShareEdit(token).custom_id(),
            "Share to Channel",
            ButtonStyle::Primary,
        )
        .emoji(emoji("📢"))
    };
    let mut row = vec![share_btn];
    if tweakable {
        row.push(
            button(
                AppAction::TweakEdit(token).custom_id(),
                "Tweak / Re-edit",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("✏️")),
        );
    }
    if can_save_workspace {
        let ws_btn = if saved_ws_path.is_some() {
            button(
                AppAction::SaveEditWorkspace(token).custom_id(),
                "Saved to /workspace",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("✅"))
            .disabled(true)
        } else {
            button(
                AppAction::SaveEditWorkspace(token).custom_id(),
                "Save to /workspace",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("💾"))
        };
        row.push(ws_btn);
    }
    row.push(
        button(
            AppAction::BackToMenu(msg_id).custom_id(),
            "Menu",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("↩️")),
    );

    let mut children = vec![v2_text(header)];
    if attach_data.is_some() {
        children.push(preview_media_component(out_name));
    }
    children.push(v2_separator());
    children.push(buttons(row));

    let mut draft = Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT), children)])
        .allowed_mentions(no_pings());
    if let Some(bytes) = attach_data {
        draft = draft.file(out_name, bytes.to_vec());
    } else {
        draft = draft.remove_all_files();
    }
    draft
}

fn transcript_card(text: &str, msg_id: u64, share_token: Option<u32>, shared: bool) -> Draft {
    let clipped = shorten(text.trim(), 3400);
    let mut children = vec![v2_text(format!("## 📝 Transcript\n{clipped}"))];
    let mut row = Vec::new();
    if let Some(tok) = share_token {
        let btn = if shared {
            button(
                AppAction::ShareTranscript(tok).custom_id(),
                "Shared to Channel",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("✅"))
            .disabled(true)
        } else {
            button(
                AppAction::ShareTranscript(tok).custom_id(),
                "Share to Channel",
                ButtonStyle::Primary,
            )
            .emoji(emoji("📢"))
        };
        row.push(btn);
    }
    row.push(
        button(
            AppAction::BackToMenu(msg_id).custom_id(),
            "Menu",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("↩️")),
    );
    children.push(v2_separator());
    children.push(buttons(row));

    Draft::new()
        .v2()
        .ephemeral()
        .remove_all_files()
        .components(vec![v2_container(Some(ACCENT), children)])
        .allowed_mentions(no_pings())
}

fn build_modal_for_op(
    msg_id: u64,
    op: MediaOp,
    prefill: Option<&HashMap<String, String>>,
) -> Modal {
    let clip_dur = cached_clip_duration(msg_id);
    let pre = |key: &str| -> Option<&str> {
        prefill
            .and_then(|m| m.get(key))
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    };
    let start_val = pre("start").unwrap_or("0");

    let default_duration = |max_dur: f64| -> Option<String> {
        if let Some(prev) = pre("duration") {
            return Some(prev.to_string());
        }
        clip_dur.map(|d| format_duration_default(d.clamp(0.5, max_dur)))
    };

    match op {
        MediaOp::VideoToGif => {
            let mut top = TextBox::short("top_text")
                .placeholder("WHEN THE BUILD PASSES")
                .max_length(120)
                .required(false);
            if let Some(v) = pre("top_text") {
                top = top.value(v);
            }
            let mut bot = TextBox::short("bottom_text")
                .placeholder("ON THE FIRST TRY")
                .max_length(120)
                .required(false);
            if let Some(v) = pre("bottom_text") {
                bot = bot.value(v);
            }
            let start = TextBox::short("start")
                .placeholder("e.g. 0 or 1:15")
                .value(start_val)
                .max_length(16)
                .required(false);
            let mut dur = TextBox::short("duration")
                .placeholder("e.g. 6 or 0:10")
                .max_length(16)
                .required(false);
            if let Some(v) = default_duration(15.0) {
                dur = dur.value(v);
            }
            let mut quality = TextBox::short("fps_width")
                .placeholder("e.g. 12, 480 (optional)")
                .max_length(24)
                .required(false);
            if let Some(v) = pre("fps_width") {
                quality = quality.value(v);
            }
            Modal::new(
                AppAction::GifCaptionModal(msg_id).custom_id(),
                "GIF + Caption",
            )
            .input("Top text (optional)", top)
            .input("Bottom text (optional)", bot)
            .input("Start time (seconds or mm:ss)", start)
            .input("Duration (seconds or mm:ss, max 15s)", dur)
            .input("FPS, Width (optional, e.g. 12, 480)", quality)
        }
        MediaOp::EditVideo => {
            let start = TextBox::short("start")
                .placeholder("e.g. 0 or 1:15")
                .value(start_val)
                .max_length(16)
                .required(false);
            let mut dur = TextBox::short("duration")
                .placeholder("e.g. 10 or 0:30")
                .max_length(16)
                .required(false);
            if let Some(v) = default_duration(60.0) {
                dur = dur.value(v);
            }
            let mut speed = TextBox::short("speed")
                .placeholder("e.g. 2.0")
                .max_length(16)
                .required(false);
            if let Some(v) = pre("speed") {
                speed = speed.value(v);
            }
            let mut mute = TextBox::short("mute")
                .placeholder("no")
                .max_length(8)
                .required(false);
            if let Some(v) = pre("mute") {
                mute = mute.value(v);
            }
            Modal::new(
                AppAction::VideoEditModal(msg_id).custom_id(),
                "Trim / Speed Video",
            )
            .input("Start time (seconds or mm:ss)", start)
            .input("Duration (seconds or mm:ss, max 60s)", dur)
            .input("Speed (optional, 0.25 to 4.0)", speed)
            .input("Mute audio? (yes / no)", mute)
        }
        MediaOp::EditAudio => {
            let start = TextBox::short("start")
                .placeholder("e.g. 0 or 0:30")
                .value(start_val)
                .max_length(16)
                .required(false);
            let mut dur = TextBox::short("duration")
                .placeholder("e.g. 15 or 1:00")
                .max_length(16)
                .required(false);
            if let Some(v) = default_duration(180.0) {
                dur = dur.value(v);
            }
            let mut speed = TextBox::short("speed")
                .placeholder("e.g. 1.5")
                .max_length(16)
                .required(false);
            if let Some(v) = pre("speed") {
                speed = speed.value(v);
            }
            let mut vol = TextBox::short("volume_db")
                .placeholder("e.g. 6")
                .max_length(16)
                .required(false);
            if let Some(v) = pre("volume_db") {
                vol = vol.value(v);
            }
            let mut fades = TextBox::short("fades")
                .placeholder("e.g. 1, 2 (fade in, fade out secs)")
                .max_length(24)
                .required(false);
            if let Some(v) = pre("fades") {
                fades = fades.value(v);
            }
            Modal::new(AppAction::AudioEditModal(msg_id).custom_id(), "Edit Audio")
                .input("Start time (seconds or mm:ss)", start)
                .input("Duration (seconds or mm:ss, max 180s)", dur)
                .input("Speed (optional, 0.5 to 3.0)", speed)
                .input("Volume dB (optional, -24 to +18)", vol)
                .input("Fade in, out secs (optional, e.g. 1, 2)", fades)
        }
        MediaOp::EditImage => {
            let mut top = TextBox::short("top_text")
                .placeholder("TOP TEXT")
                .max_length(140)
                .required(false);
            if let Some(v) = pre("top_text") {
                top = top.value(v);
            }
            let mut bot = TextBox::short("bottom_text")
                .placeholder("BOTTOM TEXT")
                .max_length(140)
                .required(false);
            if let Some(v) = pre("bottom_text") {
                bot = bot.value(v);
            }
            Modal::new(
                AppAction::ImageCaptionModal(msg_id).custom_id(),
                "Meme Caption",
            )
            .input("Top text", top)
            .input("Bottom text", bot)
        }
        MediaOp::AudioVisualizer => {
            let style = TextBox::short("style")
                .placeholder("waveform, spectrum, bars, or scope")
                .value(pre("style").unwrap_or("waveform"))
                .max_length(24)
                .required(false);
            let theme = TextBox::short("theme")
                .placeholder("teal, blurple, sunset, or mono")
                .value(pre("theme").unwrap_or("teal"))
                .max_length(24)
                .required(false);
            let mut title = TextBox::short("title")
                .placeholder("Optional title overlay")
                .max_length(100)
                .required(false);
            if let Some(v) = pre("title") {
                title = title.value(v);
            }
            Modal::new(
                AppAction::AudioVisualizer(msg_id).custom_id(),
                "Audio Visualizer",
            )
            .input("Style (waveform, spectrum, bars, scope)", style)
            .input("Theme (teal, blurple, sunset, mono)", theme)
            .input("Title overlay (optional)", title)
        }
        MediaOp::BurnSubtitles => {
            let style = TextBox::short("style")
                .placeholder("clean, box, or bold_yellow")
                .value(pre("style").unwrap_or("clean"))
                .max_length(24)
                .required(false);
            Modal::new(
                AppAction::AutoSubtitles(msg_id).custom_id(),
                "Auto-Subtitles",
            )
            .input("Subtitle style (clean, box, bold_yellow)", style)
        }
    }
}

pub async fn on_component(ctx: &BotCtx, i: &ComponentInteraction, action_str: &str) -> Result<()> {
    let Some(action) = AppAction::parse(action_str) else {
        return Ok(());
    };

    match action {
        AppAction::GifCaptionModal(msg_id) => {
            let modal = build_modal_for_op(msg_id, MediaOp::VideoToGif, None);
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::VideoEditModal(msg_id) => {
            let modal = build_modal_for_op(msg_id, MediaOp::EditVideo, None);
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::AudioEditModal(msg_id) => {
            let modal = build_modal_for_op(msg_id, MediaOp::EditAudio, None);
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::ImageCaptionModal(msg_id) => {
            let modal = build_modal_for_op(msg_id, MediaOp::EditImage, None);
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::ShareTranscript(token) => handle_share_transcript(ctx, i, token).await,
        AppAction::ShareEdit(token) => handle_share_edit(ctx, i, token).await,
        AppAction::SaveEditWorkspace(token) => handle_save_edit_workspace(ctx, i, token).await,
        AppAction::TweakEdit(token) => handle_tweak_edit(ctx, i, token).await,
        AppAction::BackToMenu(msg_id) => handle_back_to_menu(ctx, i, msg_id).await,
        AppAction::ReadAloud(msg_id) => handle_read_aloud(ctx, i, msg_id).await,
        AppAction::ExtractAudio(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditAudio,
                json!({ "op": "edit_audio", "format": "mp3" }),
                HashMap::new(),
                "🎵 Extracting MP3 audio…",
                false,
                true,
            )
            .await
        }
        AppAction::Transcribe(msg_id) => {
            i.create_response(
                ctx,
                Response::UpdateMessage(status_card(
                    "📝 Transcribing…",
                    "Listening to the audio clip — this usually takes a few seconds.",
                )),
            )
            .await?;
            match run_transcribe(ctx, i.channel_id, MessageId::new(msg_id)).await {
                Ok(text) => {
                    let tok = store_transcript(
                        i.user.id,
                        i.channel_id,
                        MessageId::new(msg_id),
                        text.clone(),
                    );
                    i.edit_response(ctx, transcript_card(&text, msg_id, Some(tok), false))
                        .await?;
                }
                Err(err) => {
                    i.edit_response(
                        ctx,
                        error_card("⚠️ Couldn't Transcribe", &format!("{err:#}"), msg_id),
                    )
                    .await?;
                }
            }
            Ok(())
        }
        AppAction::MakeGif(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::VideoToGif,
                json!({ "op": "video_to_gif" }),
                HashMap::new(),
                "🎞️ Making GIF…",
                false,
                true,
            )
            .await
        }
        AppAction::MuteVideo(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditVideo,
                json!({ "op": "edit_video", "mute": true }),
                HashMap::from([("mute".to_string(), "yes".to_string())]),
                "🔇 Muting video…",
                false,
                true,
            )
            .await
        }
        AppAction::AudioSpeed15(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditAudio,
                json!({ "op": "edit_audio", "speed": 1.5 }),
                HashMap::from([("speed".to_string(), "1.5".to_string())]),
                "⏩ Speeding up audio (1.5×)…",
                false,
                true,
            )
            .await
        }
        AppAction::AudioSpeed20(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditAudio,
                json!({ "op": "edit_audio", "speed": 2.0 }),
                HashMap::from([("speed".to_string(), "2.0".to_string())]),
                "⚡ Speeding up audio (2×)…",
                false,
                true,
            )
            .await
        }
        AppAction::AudioVisualizer(msg_id) => handle_audio_visualizer(ctx, i, msg_id).await,
        AppAction::AutoSubtitles(msg_id) => handle_auto_subtitles(ctx, i, msg_id).await,
        AppAction::AudioDspMenu(msg_id) => {
            let Some(preset) = i.values.first().map(String::as_str) else {
                return Ok(());
            };
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditAudio,
                json!({ "op": "edit_audio", "preset": preset }),
                HashMap::new(),
                &format!("🎛️ Applying audio preset ({preset})…"),
                false,
                false,
            )
            .await
        }
        AppAction::Rotate90(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditImage,
                json!({ "op": "edit_image", "rotate_deg": 90 }),
                HashMap::new(),
                "🔄 Rotating image 90°…",
                false,
                false,
            )
            .await
        }
        AppAction::FlipH(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditImage,
                json!({ "op": "edit_image", "flip": "h" }),
                HashMap::new(),
                "🪞 Flipping image…",
                false,
                false,
            )
            .await
        }
        AppAction::Grayscale(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditImage,
                json!({ "op": "edit_image", "grayscale": true }),
                HashMap::new(),
                "🖤 Applying grayscale…",
                false,
                false,
            )
            .await
        }
        AppAction::Collage(msg_id) => {
            run_quick_edit_component(
                ctx,
                i,
                msg_id,
                MediaOp::EditImage,
                json!({ "op": "edit_image", "layout": "grid" }),
                HashMap::new(),
                "🧩 Building collage…",
                true,
                false,
            )
            .await
        }
    }
}

pub async fn on_modal(ctx: &BotCtx, i: &ModalInteraction, action_str: &str) -> Result<()> {
    let Some(action) = AppAction::parse(action_str) else {
        return Ok(());
    };
    let inputs: HashMap<&str, &str> = i
        .inputs
        .iter()
        .map(|(k, v)| (k.as_str(), v.trim()))
        .collect();
    let owned_inputs: HashMap<String, String> = inputs
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();

    let (msg_id, op, args, label) = match action {
        AppAction::GifCaptionModal(msg_id) => {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("video_to_gif"));
            insert_opt_str(&inputs, "top_text", &mut obj);
            insert_opt_str(&inputs, "bottom_text", &mut obj);
            insert_opt_f64(&inputs, "start", &mut obj)?;
            insert_opt_f64(&inputs, "duration", &mut obj)?;
            if let Some(raw) = inputs.get("fps_width").copied().filter(|s| !s.is_empty()) {
                let nums: Vec<&str> = raw
                    .split([',', ' ', 'x', 'X'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(first) = nums.first() {
                    let fps: u64 = first
                        .parse()
                        .map_err(|_| user_error("FPS must be a whole number (e.g. `12, 480`)."))?;
                    obj.insert("fps".into(), json!(fps));
                }
                if let Some(second) = nums.get(1) {
                    let width: u64 = second.parse().map_err(|_| {
                        user_error("Width must be a whole number (e.g. `12, 480`).")
                    })?;
                    obj.insert("width".into(), json!(width));
                }
            }
            (msg_id, MediaOp::VideoToGif, Value::Object(obj), "GIF")
        }
        AppAction::VideoEditModal(msg_id) => {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("edit_video"));
            insert_opt_f64(&inputs, "start", &mut obj)?;
            insert_opt_f64(&inputs, "duration", &mut obj)?;
            insert_opt_f64(&inputs, "speed", &mut obj)?;
            if let Some(m) = inputs.get("mute").copied().filter(|s| !s.is_empty()) {
                let mute = parse_yes_no(m)?;
                obj.insert("mute".into(), json!(mute));
            }
            (msg_id, MediaOp::EditVideo, Value::Object(obj), "video")
        }
        AppAction::AudioEditModal(msg_id) => {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("edit_audio"));
            insert_opt_f64(&inputs, "start", &mut obj)?;
            insert_opt_f64(&inputs, "duration", &mut obj)?;
            insert_opt_f64(&inputs, "speed", &mut obj)?;
            insert_opt_f64(&inputs, "volume_db", &mut obj)?;
            if let Some(raw) = inputs.get("fades").copied().filter(|s| !s.is_empty()) {
                let nums: Vec<&str> = raw
                    .split([',', ' '])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(first) = nums.first() {
                    let fin: f64 = first.parse().map_err(|_| {
                        user_error("Fade in must be a number of seconds (e.g. `1, 2`).")
                    })?;
                    obj.insert("fade_in".into(), json!(fin));
                }
                if let Some(second) = nums.get(1) {
                    let fout: f64 = second.parse().map_err(|_| {
                        user_error("Fade out must be a number of seconds (e.g. `1, 2`).")
                    })?;
                    obj.insert("fade_out".into(), json!(fout));
                }
            }
            (msg_id, MediaOp::EditAudio, Value::Object(obj), "audio")
        }
        AppAction::AudioVisualizer(msg_id) => {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("audio_visualizer"));
            insert_opt_str(&inputs, "style", &mut obj);
            insert_opt_str(&inputs, "theme", &mut obj);
            insert_opt_str(&inputs, "title", &mut obj);
            (
                msg_id,
                MediaOp::AudioVisualizer,
                Value::Object(obj),
                "visualizer",
            )
        }
        AppAction::ImageCaptionModal(msg_id) => {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("edit_image"));
            insert_opt_str(&inputs, "top_text", &mut obj);
            insert_opt_str(&inputs, "bottom_text", &mut obj);
            if !obj.contains_key("top_text") && !obj.contains_key("bottom_text") {
                return Err(user_error("Enter at least top text or bottom text."));
            }
            (msg_id, MediaOp::EditImage, Value::Object(obj), "image")
        }
        _ => return Ok(()),
    };

    // Validate parameters synchronously before deferring so bad numbers return an instant error.
    let (payload_map, out_ext) = validate_edit_media_params(op, &args).map_err(user_error)?;
    // Update the existing ephemeral menu/preview message in place instead of stacking messages.
    i.defer(ctx).await?;
    let can_save_ws =
        ctx.can_admin(i.user.id) && ctx.allows_async("sandbox", i.guild_id, i.channel_id).await;

    match run_edit_for_preview(
        ctx,
        i.guild_id,
        i.channel_id,
        MessageId::new(msg_id),
        op,
        payload_map,
        out_ext,
        false,
    )
    .await
    {
        Ok(processed) => {
            let data = Arc::new(processed.data);
            let token = store_edit(
                i.user.id,
                i.channel_id,
                MessageId::new(msg_id),
                op,
                processed.out_name.clone(),
                Arc::clone(&data),
                owned_inputs,
                true,
            );
            i.edit_response(
                ctx,
                preview_card(
                    msg_id,
                    token,
                    &processed.out_name,
                    data.len(),
                    Some(data.as_slice()),
                    false,
                    true,
                    can_save_ws,
                    None,
                ),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                error_card(
                    &format!("⚠️ Couldn't Edit {label}"),
                    &format!("{err:#}"),
                    msg_id,
                ),
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_quick_edit_component(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    msg_id: u64,
    op: MediaOp,
    args: Value,
    last_inputs: HashMap<String, String>,
    working_title: &str,
    want_multiple: bool,
    tweakable: bool,
) -> Result<()> {
    let (payload_map, out_ext) = validate_edit_media_params(op, &args).map_err(user_error)?;
    let settings: Settings = ctx.config.feature("media_studio")?;
    let runner_msg = if settings.use_sandbox {
        "Processing in gVisor sandbox…"
    } else {
        "Processing locally…"
    };
    i.create_response(
        ctx,
        Response::UpdateMessage(status_card(working_title, runner_msg)),
    )
    .await?;
    let can_save_ws =
        ctx.can_admin(i.user.id) && ctx.allows_async("sandbox", i.guild_id, i.channel_id).await;

    match run_edit_for_preview(
        ctx,
        i.guild_id,
        i.channel_id,
        MessageId::new(msg_id),
        op,
        payload_map,
        out_ext,
        want_multiple,
    )
    .await
    {
        Ok(processed) => {
            let data = Arc::new(processed.data);
            let token = store_edit(
                i.user.id,
                i.channel_id,
                MessageId::new(msg_id),
                op,
                processed.out_name.clone(),
                Arc::clone(&data),
                last_inputs,
                tweakable,
            );
            i.edit_response(
                ctx,
                preview_card(
                    msg_id,
                    token,
                    &processed.out_name,
                    data.len(),
                    Some(data.as_slice()),
                    false,
                    tweakable,
                    can_save_ws,
                    None,
                ),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                error_card("⚠️ Media Edit Failed", &format!("{err:#}"), msg_id),
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_edit_for_preview(
    ctx: &BotCtx,
    guild_id: Option<GuildId>,
    channel: ChannelId,
    target_msg_id: MessageId,
    op: MediaOp,
    payload_map: serde_json::Map<String, Value>,
    out_ext: &'static str,
    want_multiple: bool,
) -> Result<ProcessedMedia> {
    let settings: Settings = ctx.config.feature("media_studio")?;
    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);

    let msg = get_message(&ctx.http, channel, target_msg_id)
        .await
        .map_err(|err| user_error(format!("Could not read that message: {err:#}")))?;
    let mut sources = message_media_urls(&msg, op);
    if !want_multiple {
        sources.truncate(1);
    } else {
        sources.truncate(op.max_inputs());
    }
    if sources.is_empty() {
        return Err(user_error(format!(
            "That message no longer has a {} attachment.",
            op.kind_label()
        )));
    }

    let guild = guild_id.or_else(|| ctx.cache.channel(channel).and_then(|c| c.guild_id));
    let max_output_bytes = ctx.upload_limit(guild);
    execute_edit_media_for_sources(
        &settings,
        &runner,
        channel,
        op,
        payload_map,
        out_ext,
        &sources,
        max_output_bytes,
    )
    .await
}

async fn handle_back_to_menu(ctx: &BotCtx, i: &ComponentInteraction, msg_id: u64) -> Result<()> {
    i.defer(ctx).await?;
    let msg = match get_message(&ctx.http, i.channel_id, MessageId::new(msg_id)).await {
        Ok(m) => m,
        Err(err) => {
            i.edit_response(
                ctx,
                status_card("⚠️ Message Unavailable", &format!("{err:#}")),
            )
            .await?;
            return Ok(());
        }
    };
    let detected = DetectedMedia::from_message(&msg);
    let settings: Settings = ctx.config.feature("media_studio")?;
    let sandbox_allowed = ctx.allows_async("sandbox", i.guild_id, i.channel_id).await;
    if detected.is_empty() && !(detected.has_text && sandbox_allowed) {
        i.edit_response(
            ctx,
            status_card(
                "⚠️ No Media Found",
                "That message no longer has a video, GIF, audio, or image attachment.",
            ),
        )
        .await?;
        return Ok(());
    }
    remember_media_meta(msg_id, detected.primary_duration_secs);
    i.edit_response(
        ctx,
        build_menu_card(msg_id, &detected, settings.use_sandbox, sandbox_allowed)
            .remove_all_files(),
    )
    .await?;
    Ok(())
}

async fn handle_tweak_edit(ctx: &BotCtx, i: &ComponentInteraction, token: u32) -> Result<()> {
    let info = {
        let cache = EDITS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = cache.entries.get(&token) else {
            return Err(user_error(
                "That preview expired — open `Apps → Media Studio` on the message again.",
            ));
        };
        if item.user_id != i.user.id || item.channel_id != i.channel_id {
            return Err(user_error("You can only tweak your own Media Studio edit."));
        }
        if !item.tweakable {
            return Err(user_error(
                "This quick transform doesn't have tweakable modal parameters — use Menu to pick another edit.",
            ));
        }
        (item.target_message.get(), item.op, item.last_inputs.clone())
    };
    let (msg_id, op, last_inputs) = info;
    let modal = build_modal_for_op(msg_id, op, Some(&last_inputs));
    i.create_response(ctx, Response::Modal(modal)).await
}

async fn handle_share_edit(ctx: &BotCtx, i: &ComponentInteraction, token: u32) -> Result<()> {
    let entry = {
        let mut cache = EDITS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = cache.entries.get_mut(&token) else {
            return Err(user_error(
                "That preview expired — open `Apps → Media Studio` on the message again.",
            ));
        };
        if item.user_id != i.user.id || item.channel_id != i.channel_id {
            return Err(user_error("You can only share your own Media Studio edit."));
        }
        if item.shared {
            return Err(user_error("Already shared to this channel!"));
        }
        item.shared = true;
        (
            item.target_message,
            item.out_name.clone(),
            Arc::clone(&item.data),
            item.tweakable,
            item.saved_ws_path.clone(),
        )
    };

    if let Err(err) = i.defer(ctx).await {
        rollback_edit_shared(token);
        return Err(err);
    }

    let (target_msg, out_name, data, tweakable, saved_ws) = entry;
    let byte_len = data.len();
    let caption = format!("-# Made by <@{}> via Media Studio", i.user.id);
    if let Err(err) = Draft::new()
        .content(caption)
        .reply_to(target_msg)
        .allowed_mentions(no_pings())
        .file(&out_name, (*data).clone())
        .send(&ctx.http, i.channel_id)
        .await
    {
        warn!("failed sharing media edit: {err:#}");
        rollback_edit_shared(token);
        let _ = i
            .create_followup(
                ctx,
                Draft::new()
                    .content(format!("⚠️ Couldn't share to channel: {err:#}"))
                    .ephemeral(),
            )
            .await;
        return Ok(());
    }

    let can_save_ws =
        ctx.can_admin(i.user.id) && ctx.allows_async("sandbox", i.guild_id, i.channel_id).await;
    i.edit_response(
        ctx,
        preview_card(
            target_msg.get(),
            token,
            &out_name,
            byte_len,
            None,
            true,
            tweakable,
            can_save_ws,
            saved_ws.as_deref(),
        ),
    )
    .await?;
    Ok(())
}

async fn handle_save_edit_workspace(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    token: u32,
) -> Result<()> {
    if !ctx.can_admin(i.user.id) {
        return Err(user_error(
            "Only bot admins can save previews to `/workspace`.",
        ));
    }
    if !ctx.allows_async("sandbox", i.guild_id, i.channel_id).await {
        return Err(user_error(
            "The sandbox feature is disabled in this channel.",
        ));
    }
    let entry = {
        let cache = EDITS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = cache.entries.get(&token) else {
            return Err(user_error(
                "That preview expired — open `Apps → Media Studio` on the message again.",
            ));
        };
        if item.user_id != i.user.id || item.channel_id != i.channel_id {
            return Err(user_error("You can only save your own Media Studio edit."));
        }
        (
            item.target_message,
            item.out_name.clone(),
            Arc::clone(&item.data),
            item.shared,
            item.tweakable,
        )
    };
    i.defer(ctx).await?;
    let (target_msg, out_name, data, shared, tweakable) = entry;
    let rel = format!("media/{out_name}");
    let clean_rel = crate::util::sandbox::sanitize_rel_path(&rel)
        .map_err(|err| user_error(format!("Invalid output filename `{out_name}`: {err}")))?
        .to_string_lossy()
        .into_owned();
    let ws_id =
        crate::util::sandbox::workspace_id_for(i.guild_id.map(|g| g.get()), i.user.id.get());
    let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
    client
        .write_workspace_file(&ws_id, &clean_rel, &data)
        .await
        .map_err(|err| {
            user_error(format!(
                "Couldn't save to `/workspace/{clean_rel}`: {err:#}"
            ))
        })?;
    let saved_path = format!("/workspace/{clean_rel}");
    {
        let mut cache = EDITS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = cache.entries.get_mut(&token) {
            item.saved_ws_path = Some(saved_path.clone());
        }
    }
    i.edit_response(
        ctx,
        preview_card(
            target_msg.get(),
            token,
            &out_name,
            data.len(),
            (!shared).then_some(data.as_slice()),
            shared,
            tweakable,
            true,
            Some(&saved_path),
        ),
    )
    .await?;
    Ok(())
}

async fn handle_read_aloud(ctx: &BotCtx, i: &ComponentInteraction, msg_id: u64) -> Result<()> {
    if !ctx.allows_async("sandbox", i.guild_id, i.channel_id).await {
        return Err(user_error(
            "Offline Kokoro TTS requires the sandbox feature to be enabled here.",
        ));
    }
    i.create_response(
        ctx,
        Response::UpdateMessage(status_card(
            "🗣️ Synthesizing Speech…",
            "Running offline Kokoro-82M TTS in gVisor sandbox ($0 AI cost)…",
        )),
    )
    .await?;

    let msg = match get_message(&ctx.http, i.channel_id, MessageId::new(msg_id)).await {
        Ok(m) => m,
        Err(err) => {
            i.edit_response(
                ctx,
                error_card("⚠️ Message Unavailable", &format!("{err:#}"), msg_id),
            )
            .await?;
            return Ok(());
        }
    };
    let cleaned = clean_text_for_tts(&msg.content);
    if cleaned.is_empty() {
        i.edit_response(
            ctx,
            error_card(
                "⚠️ Nothing to Read",
                "That message has no speakable text (only mentions, custom emojis, or links).",
                msg_id,
            ),
        )
        .await?;
        return Ok(());
    }
    let clipped = shorten(&cleaned, 1500);
    let client = crate::util::sandbox::SandboxClient::from_bot_config(&ctx.config);
    let job = crate::util::sandbox::TtsJob {
        user_id: i.user.id.get().to_string(),
        text: clipped,
        voice: "af_heart".to_string(),
        output: "read_aloud.mp3".to_string(),
        timeout_secs: 60,
        request_id: None,
    };
    match client.run_tts(job).await {
        Ok(res) if res.meta.exit_code == 0 => {
            if let Some(file) = res.files.into_iter().find(|f| f.path.ends_with(".mp3")) {
                let data = Arc::new(file.data);
                let token = store_edit(
                    i.user.id,
                    i.channel_id,
                    MessageId::new(msg_id),
                    MediaOp::EditAudio,
                    "read_aloud.mp3".to_string(),
                    Arc::clone(&data),
                    HashMap::new(),
                    false,
                );
                let can_save_ws = ctx.can_admin(i.user.id);
                i.edit_response(
                    ctx,
                    preview_card(
                        msg_id,
                        token,
                        "read_aloud.mp3",
                        data.len(),
                        Some(data.as_slice()),
                        false,
                        false,
                        can_save_ws,
                        None,
                    ),
                )
                .await?;
            } else {
                i.edit_response(
                    ctx,
                    error_card(
                        "⚠️ TTS Failed",
                        "Kokoro TTS did not produce an MP3 file.",
                        msg_id,
                    ),
                )
                .await?;
            }
        }
        Ok(res) => {
            let err_txt = if !res.meta.stderr.trim().is_empty() {
                shorten(res.meta.stderr.trim(), 300)
            } else {
                format!("Sandbox exited with code {}", res.meta.exit_code)
            };
            i.edit_response(ctx, error_card("⚠️ TTS Failed", &err_txt, msg_id))
                .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                error_card("⚠️ TTS Failed", &format!("{err:#}"), msg_id),
            )
            .await?;
        }
    }
    Ok(())
}

async fn handle_audio_visualizer(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    msg_id: u64,
) -> Result<()> {
    let settings: Settings = ctx.config.feature("media_studio")?;
    let runner_msg = if settings.use_sandbox {
        "Processing in gVisor sandbox…"
    } else {
        "Processing locally…"
    };
    i.create_response(
        ctx,
        Response::UpdateMessage(status_card("🌊 Rendering Visualizer…", runner_msg)),
    )
    .await?;

    let can_save_ws =
        ctx.can_admin(i.user.id) && ctx.allows_async("sandbox", i.guild_id, i.channel_id).await;
    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);
    let target_msg_id = MessageId::new(msg_id);
    let msg = match get_message(&ctx.http, i.channel_id, target_msg_id).await {
        Ok(m) => m,
        Err(err) => {
            i.edit_response(
                ctx,
                error_card("⚠️ Message Unavailable", &format!("{err:#}"), msg_id),
            )
            .await?;
            return Ok(());
        }
    };

    let mut sources = message_media_urls(&msg, MediaOp::AudioVisualizer);
    sources.truncate(1);
    if sources.is_empty() {
        i.edit_response(
            ctx,
            error_card(
                "⚠️ No Audio Found",
                "That message no longer has an audio or video attachment.",
                msg_id,
            ),
        )
        .await?;
        return Ok(());
    }

    let default_title = msg
        .attachments
        .first()
        .and_then(|att| {
            att.filename
                .rsplit_once('.')
                .map(|(stem, _)| stem)
                .or(Some(att.filename.as_str()))
        })
        .map(|s| s.replace(['_', '-'], " "))
        .map(|s| shorten(s.trim(), 80))
        .filter(|s| !s.is_empty());

    let mut args = serde_json::Map::new();
    args.insert("op".into(), json!("audio_visualizer"));
    args.insert("style".into(), json!("waveform"));
    args.insert("theme".into(), json!("teal"));
    let mut last_inputs = HashMap::from([
        ("style".to_string(), "waveform".to_string()),
        ("theme".to_string(), "teal".to_string()),
    ]);
    if let Some(title) = default_title {
        args.insert("title".into(), json!(title));
        last_inputs.insert("title".to_string(), title);
    }

    let (payload_map, out_ext) =
        validate_edit_media_params(MediaOp::AudioVisualizer, &Value::Object(args))
            .map_err(user_error)?;
    let guild = i
        .guild_id
        .or_else(|| ctx.cache.channel(i.channel_id).and_then(|c| c.guild_id));
    let max_output_bytes = ctx.upload_limit(guild);

    match execute_edit_media_for_sources(
        &settings,
        &runner,
        i.channel_id,
        MediaOp::AudioVisualizer,
        payload_map,
        out_ext,
        &sources,
        max_output_bytes,
    )
    .await
    {
        Ok(processed) => {
            let data = Arc::new(processed.data);
            let token = store_edit(
                i.user.id,
                i.channel_id,
                target_msg_id,
                MediaOp::AudioVisualizer,
                processed.out_name.clone(),
                Arc::clone(&data),
                last_inputs,
                true,
            );
            i.edit_response(
                ctx,
                preview_card(
                    msg_id,
                    token,
                    &processed.out_name,
                    data.len(),
                    Some(data.as_slice()),
                    false,
                    true,
                    can_save_ws,
                    None,
                ),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                error_card("⚠️ Visualizer Failed", &format!("{err:#}"), msg_id),
            )
            .await?;
        }
    }
    Ok(())
}

async fn handle_auto_subtitles(ctx: &BotCtx, i: &ComponentInteraction, msg_id: u64) -> Result<()> {
    i.create_response(
        ctx,
        Response::UpdateMessage(status_card(
            "💬 Generating Subtitles…",
            "Transcribing speech timestamps and burning subtitles into the video…",
        )),
    )
    .await?;

    let can_save_ws =
        ctx.can_admin(i.user.id) && ctx.allows_async("sandbox", i.guild_id, i.channel_id).await;
    match run_auto_subtitles(ctx, i.guild_id, i.channel_id, MessageId::new(msg_id)).await {
        Ok(processed) => {
            let data = Arc::new(processed.data);
            let token = store_edit(
                i.user.id,
                i.channel_id,
                MessageId::new(msg_id),
                MediaOp::BurnSubtitles,
                processed.out_name.clone(),
                Arc::clone(&data),
                HashMap::new(),
                false,
            );
            i.edit_response(
                ctx,
                preview_card(
                    msg_id,
                    token,
                    &processed.out_name,
                    data.len(),
                    Some(data.as_slice()),
                    false,
                    false,
                    can_save_ws,
                    None,
                ),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                error_card("⚠️ Auto-Subtitles Failed", &format!("{err:#}"), msg_id),
            )
            .await?;
        }
    }
    Ok(())
}

async fn run_auto_subtitles(
    ctx: &BotCtx,
    guild_id: Option<GuildId>,
    channel: ChannelId,
    target_msg_id: MessageId,
) -> Result<ProcessedMedia> {
    let provider = ctx
        .ai
        .chat()
        .ok_or_else(|| user_error("No AI model is configured right now."))?;
    if !provider.hears_audio() {
        return Err(user_error(
            "The active AI provider does not support audio transcription (Gemini is required).",
        ));
    }

    let msg = get_message(&ctx.http, channel, target_msg_id)
        .await
        .map_err(|err| user_error(format!("Could not read that message: {err:#}")))?;
    let mut video_sources = message_media_urls(&msg, MediaOp::BurnSubtitles);
    video_sources.truncate(1);
    let Some((url, ext)) = video_sources.first().cloned() else {
        return Err(user_error("That message no longer has a video attachment."));
    };

    let settings: Settings = ctx.config.feature("media_studio")?;
    let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);

    // Download the source video once and reuse its bytes for both audio extraction and subtitle burn.
    let max_input = settings
        .max_input_bytes
        .clamp(1024 * 1024, MAX_TOTAL_INPUT_BYTES);
    let video_bytes = download_discord_cdn(&url, max_input).await.map_err(|err| {
        warn!(%channel, url, "auto_subtitles download failed: {err:#}");
        user_error(format!("Could not download attachment: {err:#}"))
    })?;
    let input_name = format!("input_0.{ext}");

    let (audio_payload, audio_ext) = validate_edit_media_params(
        MediaOp::EditAudio,
        &json!({ "op": "edit_audio", "format": "mp3", "duration": 60.0 }),
    )
    .map_err(user_error)?;
    let extracted = execute_edit_media_for_inputs(
        &settings,
        &runner,
        channel,
        MediaOp::EditAudio,
        audio_payload,
        audio_ext,
        vec![(input_name.clone(), video_bytes.clone())],
        MAX_AUDIO_TRANSCRIBE_BYTES,
    )
    .await?;

    let request = ChatRequest {
        system: TRANSCRIBE_CUES_SYSTEM.to_string(),
        input: Input::Full(vec![Turn {
            role: Role::User,
            parts: vec![
                Part::Audio(ModelFile {
                    name: "audio.mp3".to_string(),
                    mime: "audio/mpeg".to_string(),
                    data: Arc::new(extracted.data),
                }),
                Part::Text(
                    "Generate timestamped subtitle cues as a JSON array for this clip.".to_string(),
                ),
            ],
        }]),
        tools: Vec::new(),
        cache_key: "media_studio:subtitles".to_string(),
        job: "transcribe",
        answer_now: false,
    };

    let completed = complete(provider.as_ref(), request, &NoTools, 0).await?;
    let fallback_dur = cached_clip_duration(target_msg_id.get()).unwrap_or(15.0);
    let cues = parse_subtitle_cues(&completed.text, fallback_dur);
    if cues.is_empty() {
        return Err(user_error("No speech was detected in that video."));
    }

    let args = json!({
        "op": "burn_subtitles",
        "style": "clean",
        "cues": cues,
    });
    let (burn_payload, burn_ext) =
        validate_edit_media_params(MediaOp::BurnSubtitles, &args).map_err(user_error)?;
    let guild = guild_id.or_else(|| ctx.cache.channel(channel).and_then(|c| c.guild_id));
    let max_output_bytes = ctx.upload_limit(guild);
    execute_edit_media_for_inputs(
        &settings,
        &runner,
        channel,
        MediaOp::BurnSubtitles,
        burn_payload,
        burn_ext,
        vec![(input_name, video_bytes)],
        max_output_bytes,
    )
    .await
}

/// Strips Discord mentions (`<@...>`, `<@&...>`, `<#...>`), custom emojis (`<:name:id>`,
/// `<a:name:id>`), and `http(s)://` URLs before offline Kokoro TTS.
fn clean_text_for_tts(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'<'
            && let Some(rel_end) = raw[idx..].find('>')
        {
            let token = &raw[idx + 1..idx + rel_end];
            let is_mention = (token.starts_with('@') || token.starts_with('#'))
                && token[1..]
                    .trim_start_matches(['!', '&'])
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                && !token[1..].trim_start_matches(['!', '&']).is_empty();
            let is_emoji = (token.starts_with(':') || token.starts_with("a:"))
                && token.rsplit_once(':').is_some_and(|(_, id)| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
                });
            let is_angle_url = (token.starts_with("https://") || token.starts_with("http://"))
                && !token.chars().any(char::is_whitespace);
            if is_mention || is_emoji || is_angle_url {
                idx += rel_end + 1;
                out.push(' ');
                continue;
            }
        }
        let rest = &raw[idx..];
        if rest.starts_with("https://") || rest.starts_with("http://") {
            let end_rel = rest
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\''))
                .unwrap_or(rest.len());
            idx += end_rel;
            out.push(' ');
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_subtitle_cues(raw: &str, fallback_duration_secs: f64) -> Vec<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(str::trim)
        .and_then(|s| s.strip_suffix("```").map(str::trim))
        .unwrap_or(trimmed);

    let json_candidate = if let (Some(a), Some(b)) = (stripped.find('['), stripped.rfind(']'))
        && a < b
    {
        &stripped[a..=b]
    } else {
        stripped
    };

    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(json_candidate) {
        let mut parsed = Vec::new();
        for item in arr.into_iter().take(200) {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(start) = obj.get("start").and_then(Value::as_f64) else {
                continue;
            };
            let Some(end) = obj.get("end").and_then(Value::as_f64) else {
                continue;
            };
            let Some(text) = obj.get("text").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if start.is_finite()
                && end.is_finite()
                && start >= 0.0
                && end > start
                && !text.is_empty()
            {
                parsed.push(json!({
                    "start": start,
                    "end": end,
                    "text": shorten(text, 160),
                }));
            }
        }
        if !parsed.is_empty() {
            return parsed;
        }
    }

    // Fallback: split plain transcript into timed ~8-word chunks across clip duration.
    let words: Vec<&str> = stripped.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let chunks: Vec<String> = words.chunks(8).take(200).map(|w| w.join(" ")).collect();
    let total_dur = fallback_duration_secs.clamp(2.0, 60.0);
    let step = (total_dur / chunks.len() as f64).max(0.6);
    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, text)| {
            let start = (idx as f64) * step;
            let end = start + step;
            json!({
                "start": (start * 100.0).round() / 100.0,
                "end": (end * 100.0).round() / 100.0,
                "text": text,
            })
        })
        .collect()
}

fn rollback_edit_shared(token: u32) {
    let mut cache = EDITS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = cache.entries.get_mut(&token) {
        item.shared = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn store_edit(
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    op: MediaOp,
    out_name: String,
    data: Arc<Vec<u8>>,
    last_inputs: HashMap<String, String>,
    tweakable: bool,
) -> u32 {
    let mut cache = EDITS.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(
        user_id,
        channel_id,
        target_message,
        op,
        out_name,
        data,
        last_inputs,
        tweakable,
    )
}

async fn run_transcribe(
    ctx: &BotCtx,
    channel: ChannelId,
    target_msg_id: MessageId,
) -> Result<String> {
    let provider = ctx
        .ai
        .chat()
        .ok_or_else(|| user_error("No AI model is configured right now."))?;
    if !provider.hears_audio() {
        return Err(user_error(
            "The active AI provider does not support audio transcription (Gemini is required).",
        ));
    }

    let msg = get_message(&ctx.http, channel, target_msg_id)
        .await
        .map_err(|err| user_error(format!("Could not read that message: {err:#}")))?;

    let audio_sources = message_media_urls(&msg, MediaOp::EditAudio);
    let Some((url, ext)) = audio_sources.first().cloned() else {
        return Err(user_error(
            "That message has no audio or video to transcribe.",
        ));
    };

    let is_video = is_video_source(&msg, &url, &ext);

    // For videos, extract a compact MP3 audio track via media_studio.py first so even large
    // videos transcribe quickly without uploading tens of MB of video pixels.
    let (audio_bytes, audio_name, audio_mime) = if is_video {
        let settings: Settings = ctx.config.feature("media_studio")?;
        let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);
        let args = json!({ "op": "edit_audio", "format": "mp3", "duration": 180.0 });
        let (payload_map, out_ext) =
            validate_edit_media_params(MediaOp::EditAudio, &args).map_err(user_error)?;
        let processed = execute_edit_media_for_sources(
            &settings,
            &runner,
            channel,
            MediaOp::EditAudio,
            payload_map,
            out_ext,
            &[(url, ext)],
            MAX_AUDIO_TRANSCRIBE_BYTES,
        )
        .await?;
        (
            processed.data,
            "audio.mp3".to_string(),
            "audio/mpeg".to_string(),
        )
    } else {
        let bytes = download_discord_cdn(&url, MAX_AUDIO_TRANSCRIBE_BYTES)
            .await
            .map_err(|err| user_error(format!("Could not download audio: {err:#}")))?;
        let mime = audio_mime_for_ext(&ext).to_string();
        (bytes, format!("audio.{ext}"), mime)
    };

    if audio_bytes.is_empty() {
        return Err(user_error("The audio clip was empty."));
    }

    let request = ChatRequest {
        system: TRANSCRIBE_SYSTEM.to_string(),
        input: Input::Full(vec![Turn {
            role: Role::User,
            parts: vec![
                Part::Audio(ModelFile {
                    name: audio_name,
                    mime: audio_mime,
                    data: std::sync::Arc::new(audio_bytes),
                }),
                Part::Text("Please transcribe this audio.".to_string()),
            ],
        }]),
        tools: Vec::new(),
        cache_key: "media_studio:transcribe".to_string(),
        job: "transcribe",
        answer_now: false,
    };

    let completed = complete(provider.as_ref(), request, &NoTools, 0).await?;
    let transcript = completed.text.trim().to_string();
    if transcript.is_empty() {
        return Err(user_error("No speech was detected in that clip."));
    }
    info!(
        channel = %channel,
        target = %target_msg_id,
        chars = transcript.len(),
        "transcribed media via Apps -> Media Studio"
    );
    Ok(transcript)
}

async fn handle_share_transcript(ctx: &BotCtx, i: &ComponentInteraction, token: u32) -> Result<()> {
    let entry = {
        let mut cache = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = cache.entries.get_mut(&token) else {
            return Err(user_error(
                "That transcript expired — run `Apps → Media Studio → Transcribe` again.",
            ));
        };
        if item.user_id != i.user.id || item.channel_id != i.channel_id {
            return Err(user_error("You can only share your own transcript."));
        }
        if item.shared {
            return Err(user_error("Already shared to this channel!"));
        }
        item.shared = true;
        (item.target_message, item.text.clone())
    };

    if let Err(err) = i.defer(ctx).await {
        rollback_shared(token);
        return Err(err);
    }

    let (target_msg, text) = entry;
    let link = message_link(i.guild_id, i.channel_id, target_msg);
    let body = format!(
        "📝 **Transcript** (shared by <@{}> for {link}):\n{}",
        i.user.id, text
    );
    let parts = split_message(&body, DISCORD_LIMIT);
    for (idx, part) in parts.into_iter().enumerate() {
        let mut draft = Draft::new().content(part).allowed_mentions(no_pings());
        if idx == 0 {
            draft = draft.reply_to(target_msg);
        }
        if let Err(err) = draft.send(&ctx.http, i.channel_id).await {
            warn!("failed sharing transcript: {err:#}");
            rollback_shared(token);
            let _ = i
                .create_followup(
                    ctx,
                    Draft::new()
                        .content(format!("⚠️ Couldn't share transcript to channel: {err:#}"))
                        .ephemeral(),
                )
                .await;
            return Ok(());
        }
    }

    i.edit_response(
        ctx,
        transcript_card(&text, target_msg.get(), Some(token), true),
    )
    .await?;
    Ok(())
}

fn rollback_shared(token: u32) {
    let mut cache = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = cache.entries.get_mut(&token) {
        item.shared = false;
    }
}

fn store_transcript(
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    text: String,
) -> u32 {
    let mut cache = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(user_id, channel_id, target_message, text)
}

/// Checks whether a matched media source is a video (by file extension, attachment
/// `content_type` like `video/mp4`, or embed video URL) so extensionless videos still
/// extract an audio track before transcription.
fn is_video_source(msg: &Message, url: &str, ext: &str) -> bool {
    if matches!(ext, "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v") {
        return true;
    }
    if msg.attachments.iter().any(|att| {
        att.url == url
            && att.content_type.as_deref().is_some_and(|ct| {
                ct.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("video/")
            })
    }) {
        return true;
    }
    msg.embeds.iter().any(|embed| {
        embed
            .video
            .as_ref()
            .is_some_and(|v| v.proxy_url.as_deref() == Some(url) || v.url.as_deref() == Some(url))
    })
}

fn audio_mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "m4a" | "aac" => "audio/mp4",
        _ => "audio/mpeg",
    }
}

fn insert_opt_str(
    inputs: &HashMap<&str, &str>,
    key: &str,
    obj: &mut serde_json::Map<String, Value>,
) {
    if let Some(val) = inputs.get(key).copied().filter(|s| !s.is_empty()) {
        obj.insert(key.to_string(), json!(val));
    }
}

fn parse_timestamp_or_f64(raw: &str, allow_timestamp: bool) -> Option<f64> {
    let trimmed = raw.trim();
    if allow_timestamp && trimmed.contains(':') {
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() == 2 {
            let mins: u64 = parts[0].trim().parse().ok()?;
            let secs: f64 = parts[1].trim().parse().ok()?;
            if !secs.is_finite() || secs < 0.0 || secs >= 60.0 {
                return None;
            }
            return Some((mins as f64) * 60.0 + secs);
        } else if parts.len() == 3 {
            let hours: u64 = parts[0].trim().parse().ok()?;
            let mins: u64 = parts[1].trim().parse().ok()?;
            let secs: f64 = parts[2].trim().parse().ok()?;
            if mins >= 60 || !secs.is_finite() || secs < 0.0 || secs >= 60.0 {
                return None;
            }
            return Some((hours as f64) * 3600.0 + (mins as f64) * 60.0 + secs);
        }
        return None;
    }
    let num: f64 = trimmed.parse().ok()?;
    num.is_finite().then_some(num)
}

fn insert_opt_f64(
    inputs: &HashMap<&str, &str>,
    key: &str,
    obj: &mut serde_json::Map<String, Value>,
) -> Result<()> {
    if let Some(raw) = inputs.get(key).copied().filter(|s| !s.is_empty()) {
        let allow_ts = matches!(key, "start" | "duration");
        let num = parse_timestamp_or_f64(raw, allow_ts).ok_or_else(|| {
            if allow_ts {
                user_error(format!("`{key}` must be seconds or `mm:ss` (got '{raw}')."))
            } else {
                user_error(format!("`{key}` must be a finite number (got '{raw}')."))
            }
        })?;
        obj.insert(key.to_string(), json!(num));
    }
    Ok(())
}

fn parse_yes_no(raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "yes" | "y" | "true" | "1" | "mute" => Ok(true),
        "no" | "n" | "false" | "0" => Ok(false),
        other => Err(user_error(format!(
            "`mute` must be `yes` or `no` (got '{other}')."
        ))),
    }
}

struct NoTools;

#[async_trait]
impl ToolRunner for NoTools {
    async fn run(&self, call: &ToolCall) -> ToolReply {
        format!("Error: no tools are available (called {}).", call.name).into()
    }
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::message::MessageFlags;
    use twilight_model::channel::message::component::Component;

    use super::*;

    #[test]
    fn action_ids_round_trip_and_reject_invalid() {
        for action in [
            AppAction::MakeGif(12345),
            AppAction::GifCaptionModal(12345),
            AppAction::VideoEditModal(12345),
            AppAction::MuteVideo(12345),
            AppAction::Transcribe(12345),
            AppAction::AudioSpeed15(12345),
            AppAction::AudioSpeed20(12345),
            AppAction::AudioEditModal(12345),
            AppAction::AudioVisualizer(12345),
            AppAction::AudioDspMenu(12345),
            AppAction::AutoSubtitles(12345),
            AppAction::ImageCaptionModal(12345),
            AppAction::Rotate90(12345),
            AppAction::FlipH(12345),
            AppAction::Grayscale(12345),
            AppAction::Collage(12345),
            AppAction::ShareTranscript(999),
            AppAction::ShareEdit(777),
            AppAction::TweakEdit(778),
            AppAction::BackToMenu(12345),
        ] {
            let full = action.custom_id();
            let rest = full.strip_prefix("media_studio:").unwrap();
            assert_eq!(AppAction::parse(rest), Some(action));
        }
        assert_eq!(AppAction::parse("gif:0"), None);
        assert_eq!(AppAction::parse("gif:abc"), None);
        assert_eq!(AppAction::parse("unknown:123"), None);
    }

    #[test]
    fn menu_card_adapts_rows_to_detected_media_and_satisfies_v2() {
        // Pure video (can transcribe, no separate audio clip): video row (5) + Extract MP3 row (1).
        let video_card = build_menu_card(
            555,
            &DetectedMedia {
                videos: 1,
                has_real_video: true,
                audio: 0,
                can_transcribe: true,
                images: 0,
                has_text: false,
                items: vec![MediaSummary {
                    filename: "clip.mp4".into(),
                    width: Some(1920),
                    height: Some(1080),
                    size_bytes: 4_404_019,
                    duration_secs: Some(42.0),
                }],
                primary_duration_secs: Some(42.0),
            },
            true,
            true,
        );
        assert!(video_card.content.is_none());
        assert!(video_card.embeds.is_none());
        let flags = video_card.flags.unwrap();
        assert!(flags.contains(MessageFlags::IS_COMPONENTS_V2));
        assert!(flags.contains(MessageFlags::EPHEMERAL));
        let Component::Container(c) = &video_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        let Component::TextDisplay(header) = &c.components[0] else {
            panic!("expected header text");
        };
        assert!(header.content.contains("clip.mp4"), "{}", header.content);
        assert!(header.content.contains("1920×1080"), "{}", header.content);
        assert!(header.content.contains("0:42"), "{}", header.content);
        assert!(header.content.contains("4.2 MB"), "{}", header.content);
        assert!(
            header.content.contains("gVisor sandbox"),
            "{}",
            header.content
        );
        assert_eq!(c.components.len(), 4);
        let Component::ActionRow(row) = &c.components[2] else {
            panic!("expected ActionRow");
        };
        assert_eq!(row.components.len(), 5);

        // Pure GIF (no real video, no audio): 3 GIF buttons (no Mute, no Transcribe, no duplicate Image row).
        let gif_card = build_menu_card(
            555,
            &DetectedMedia {
                videos: 1,
                has_real_video: false,
                audio: 0,
                can_transcribe: false,
                images: 0,
                has_text: false,
                items: Vec::new(),
                primary_duration_secs: None,
            },
            true,
            true,
        );
        let Component::Container(gc) = &gif_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        assert_eq!(gc.components.len(), 3);
        let Component::ActionRow(grow) = &gc.components[2] else {
            panic!("expected video ActionRow");
        };
        assert_eq!(grow.components.len(), 3);
        for btn in &grow.components {
            if let Component::Button(b) = btn {
                assert_ne!(b.custom_id.as_deref(), Some("media_studio:tx:555"));
                assert_ne!(b.custom_id.as_deref(), Some("media_studio:mute:555"));
            }
        }

        // Mixed video + audio + image: 5 action rows within Discord's 5-row / 25-component budget.
        let mixed_card = build_menu_card(
            555,
            &DetectedMedia {
                videos: 1,
                has_real_video: true,
                audio: 1,
                can_transcribe: true,
                images: 2,
                has_text: false,
                items: Vec::new(),
                primary_duration_secs: None,
            },
            true,
            true,
        );
        let Component::Container(mc) = &mixed_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        // Header + separator + video row1 + video row2 + audio row + DSP select row + image row = 7 children (5 action rows).
        assert_eq!(mc.components.len(), 7);
        let mut seen_ids = HashSet::new();
        let mut action_rows = 0usize;
        for comp in &mc.components {
            if let Component::ActionRow(ar) = comp {
                action_rows += 1;
                assert!(ar.components.len() <= 5);
                for b in &ar.components {
                    match b {
                        Component::Button(btn) => {
                            let cid = btn.custom_id.as_deref().unwrap();
                            assert!(seen_ids.insert(cid), "duplicate custom_id {cid}");
                        }
                        Component::SelectMenu(sm) => {
                            assert!(
                                seen_ids.insert(sm.custom_id.as_str()),
                                "duplicate custom_id {}",
                                sm.custom_id
                            );
                            assert_eq!(sm.options.as_ref().map(Vec::len), Some(6));
                        }
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(action_rows, 5);
        assert!(seen_ids.contains("media_studio:tx:555"));
        assert!(seen_ids.contains("media_studio:aud15:555"));
        assert!(seen_ids.contains("media_studio:aud_vis:555"));
        assert!(seen_ids.contains("media_studio:aud_dsp:555"));
        assert!(seen_ids.contains("media_studio:sub:555"));
        assert!(seen_ids.contains("media_studio:ext_aud:555"));

        // Multi-image message includes Collage button (5 buttons).
        let collage_card = build_menu_card(
            555,
            &DetectedMedia {
                videos: 0,
                has_real_video: false,
                audio: 0,
                can_transcribe: false,
                images: 3,
                has_text: false,
                items: Vec::new(),
                primary_duration_secs: None,
            },
            false,
            false,
        );
        let Component::Container(ic) = &collage_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        let Component::ActionRow(irow) = &ic.components[2] else {
            panic!("expected image row");
        };
        assert_eq!(irow.components.len(), 5);
    }

    #[test]
    fn insert_opt_f64_accepts_timestamps_and_rejects_non_finite() {
        for bad in [
            "NaN", "nan", "inf", "-inf", "Infinity", "1:60", "1:2:3:4", "-1:00",
        ] {
            let inputs = HashMap::from([("start", bad)]);
            let mut obj = serde_json::Map::new();
            assert!(
                insert_opt_f64(&inputs, "start", &mut obj).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        // Speed rejects colon timestamps
        let bad_speed = HashMap::from([("speed", "1:30")]);
        assert!(insert_opt_f64(&bad_speed, "speed", &mut serde_json::Map::new()).is_err());

        let inputs = HashMap::from([("start", "1:15"), ("duration", "0:08.5"), ("speed", "1.5")]);
        let mut obj = serde_json::Map::new();
        insert_opt_f64(&inputs, "start", &mut obj).unwrap();
        insert_opt_f64(&inputs, "duration", &mut obj).unwrap();
        insert_opt_f64(&inputs, "speed", &mut obj).unwrap();
        assert_eq!(obj["start"], json!(75.0));
        assert_eq!(obj["duration"], json!(8.5));
        assert_eq!(obj["speed"], json!(1.5));

        let hms = HashMap::from([("start", "1:02:03.5")]);
        let mut hms_obj = serde_json::Map::new();
        insert_opt_f64(&hms, "start", &mut hms_obj).unwrap();
        assert_eq!(hms_obj["start"], json!(3723.5));
    }

    #[test]
    fn edit_cache_evicts_oldest_fifo_and_preview_card_has_controls() {
        let mut cache = EditCache::default();
        let u = UserId::new(1);
        let c = ChannelId::new(2);
        let m = MessageId::new(3);

        let mut tokens = Vec::new();
        for i in 0..MAX_CACHED_EDITS {
            tokens.push(cache.insert(
                u,
                c,
                m,
                MediaOp::VideoToGif,
                format!("clip_{i}.gif"),
                Arc::new(vec![0u8; 32]),
                HashMap::new(),
                true,
            ));
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_EDITS);
        let newest_bytes = Arc::new(vec![0u8; 32]);
        let newest = cache.insert(
            u,
            c,
            m,
            MediaOp::VideoToGif,
            "newest.gif".into(),
            Arc::clone(&newest_bytes),
            HashMap::new(),
            true,
        );
        assert_eq!(cache.entries.len(), MAX_CACHED_EDITS);
        assert!(!cache.entries.contains_key(&tokens[0]));
        assert!(cache.entries.contains_key(&tokens[1]));
        assert!(cache.entries.contains_key(&newest));
        assert!(Arc::ptr_eq(&cache.entries[&newest].data, &newest_bytes));

        let card = preview_card(
            3,
            newest,
            "newest.gif",
            3,
            Some(&[1, 2, 3]),
            false,
            true,
            true,
            None,
        );
        assert_eq!(card.files.len(), 1);
        let Component::Container(container) = &card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 container");
        };
        assert!(matches!(
            container.components[1],
            Component::MediaGallery(_)
        ));
        let Component::ActionRow(row) = &container.components[3] else {
            panic!("expected button row");
        };
        // Share + Tweak + Save to /workspace + Menu = 4 buttons.
        assert_eq!(row.components.len(), 4);

        // Shared confirmation card omits the attachment + preview media component and sets remove_all_files.
        let shared_card = preview_card(3, newest, "newest.gif", 3, None, true, true, true, None);
        assert!(shared_card.files.is_empty());
        assert_eq!(shared_card.keep_files, Some(Vec::new()));
        let Component::Container(sc) = &shared_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 container");
        };
        assert_eq!(sc.components.len(), 3);
        assert!(matches!(sc.components[0], Component::TextDisplay(_)));
        assert!(matches!(sc.components[1], Component::Separator(_)));
        assert!(matches!(sc.components[2], Component::ActionRow(_)));

        // Non-tweakable quick edit omits Tweak / Re-edit (Share + Menu = 2 buttons).
        let audio_card = preview_card(
            3,
            newest,
            "edited.mp3",
            3,
            Some(&[1, 2, 3]),
            false,
            false,
            false,
            None,
        );
        let Component::Container(ac) = &audio_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 container");
        };
        assert!(matches!(ac.components[1], Component::File(_)));
        let Component::ActionRow(arow) = &ac.components[3] else {
            panic!("expected audio button row");
        };
        assert_eq!(arow.components.len(), 2);

        let err = error_card("Oops", "failed", 3);
        let Component::Container(ec) = &err.components.as_ref().unwrap()[0] else {
            panic!("expected V2 container");
        };
        assert!(matches!(ec.components[2], Component::ActionRow(_)));
    }

    #[test]
    fn transcript_cache_evicts_oldest_fifo() {
        let mut cache = TranscriptCache::default();
        let u = UserId::new(1);
        let c = ChannelId::new(2);
        let m = MessageId::new(3);

        let mut tokens = Vec::new();
        for i in 0..MAX_CACHED_TRANSCRIPTS {
            tokens.push(cache.insert(u, c, m, format!("tx-{i}")));
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_TRANSCRIPTS);

        // Inserting one more evicts strictly the first (oldest) token, keeping all newer ones.
        let newest = cache.insert(u, c, m, "newest".into());
        assert_eq!(cache.entries.len(), MAX_CACHED_TRANSCRIPTS);
        assert!(!cache.entries.contains_key(&tokens[0]));
        assert!(cache.entries.contains_key(&tokens[1]));
        assert!(cache.entries.contains_key(&newest));
    }

    #[test]
    fn yes_no_parsing() {
        assert!(parse_yes_no("yes").unwrap());
        assert!(parse_yes_no("TRUE").unwrap());
        assert!(!parse_yes_no("no").unwrap());
        assert!(!parse_yes_no("0").unwrap());
        assert!(parse_yes_no("maybe").is_err());
    }

    #[test]
    fn clean_text_for_tts_strips_mentions_emojis_and_urls() {
        assert_eq!(
            clean_text_for_tts(
                "Hey <@123456> <@!99> check <#42> <@&77> <:wave:111> <a:spin:222> https://example.com/test?a=1 right now!"
            ),
            "Hey check right now!"
        );
        assert_eq!(
            clean_text_for_tts("<@123> <:lol:456> http://foo.bar <https://example.com/a>"),
            ""
        );
        assert_eq!(
            clean_text_for_tts("Look at <https://example.com> now!"),
            "Look at now!"
        );
        assert_eq!(clean_text_for_tts("Hello world!"), "Hello world!");
    }

    #[test]
    fn parse_subtitle_cues_parses_json_and_falls_back_to_plain_text() {
        let json_cues = parse_subtitle_cues(
            "```json\n[{\"start\": 0.0, \"end\": 1.5, \"text\": \"Hi there\"}]\n```",
            10.0,
        );
        assert_eq!(json_cues.len(), 1);
        assert_eq!(json_cues[0]["text"], json!("Hi there"));

        let fallback =
            parse_subtitle_cues("One two three four five six seven eight nine ten", 10.0);
        assert_eq!(fallback.len(), 2);
        assert_eq!(fallback[0]["start"], json!(0.0));
        assert!(fallback[1]["end"].as_f64().unwrap() > fallback[1]["start"].as_f64().unwrap());
    }
}
