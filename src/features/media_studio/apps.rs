//! Right-click `Apps → Media Studio` quick actions on any message with video, GIF,
//! audio/voice notes, or images.
//!
//! Opens an ephemeral Discord Components V2 menu tailored to the message's attachments:
//! - Video / GIF: `Make GIF`, `GIF + Caption…`, `Trim / Speed…`, `Mute`, `Transcribe`
//! - Audio / Voice note: `Transcribe`, `1.5× Speed`, `2× Speed`, `Edit Audio…`
//! - Images: `Meme Caption…`, `Rotate 90°`, `Flip`, `Grayscale`, plus `Collage` when 2+ images
//!
//! All media transformations run directly via `scripts/media_studio.py` (offloading to the
//! Tailscale GPU worker with VPS fallback) at $0 AI cost. `Transcribe` uses the configured
//! audio-capable AI provider (job `"transcribe"`) and includes a one-click `Share to Channel` button.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use serde_json::{Value, json};
use tracing::{info, warn};
use twilight_model::channel::message::component::ButtonStyle;

use super::{
    MediaOp, ProcessedMedia, Settings, download_discord_cdn, execute_edit_media_for_sources,
    message_media_urls, validate_edit_media_params,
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
    ChannelId, Draft, Message, MessageId, Modal, TextBox, UserId, button, buttons, emoji,
    get_message, message_link, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::mujoco::Runner;
use crate::util::shorten;
use crate::util::split::{DISCORD_LIMIT, split_message};

const ACCENT: u32 = 0x2bc4b4;
const MAX_AUDIO_TRANSCRIBE_BYTES: usize = 20 * 1024 * 1024;
const MAX_CACHED_TRANSCRIPTS: usize = 64;

const TRANSCRIBE_SYSTEM: &str = "\
You transcribe spoken audio from a Discord voice message, audio clip, or video cleanly and accurately.
- Return the verbatim transcript in the spoken language (with light punctuation and paragraph breaks for readability).
- If there are multiple distinct speakers, separate them cleanly with line breaks.
- If the audio is music, sound effects, or has no clear speech, briefly say what is heard.
- Do not add preambles like \"Here is the transcript:\" — output only the transcript itself.";

struct CachedTranscript {
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    text: String,
    shared: bool,
}

static TRANSCRIPTS: LazyLock<Mutex<HashMap<u32, CachedTranscript>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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
    Transcribe(u64),
    AudioSpeed15(u64),
    AudioSpeed20(u64),
    AudioEditModal(u64),
    ImageCaptionModal(u64),
    Rotate90(u64),
    FlipH(u64),
    Grayscale(u64),
    Collage(u64),
    ShareTranscript(u32),
}

impl AppAction {
    pub fn custom_id(self) -> String {
        match self {
            Self::MakeGif(m) => format!("media_studio:gif:{m}"),
            Self::GifCaptionModal(m) => format!("media_studio:gif_cap:{m}"),
            Self::VideoEditModal(m) => format!("media_studio:vid_edit:{m}"),
            Self::MuteVideo(m) => format!("media_studio:mute:{m}"),
            Self::Transcribe(m) => format!("media_studio:tx:{m}"),
            Self::AudioSpeed15(m) => format!("media_studio:aud15:{m}"),
            Self::AudioSpeed20(m) => format!("media_studio:aud20:{m}"),
            Self::AudioEditModal(m) => format!("media_studio:aud_edit:{m}"),
            Self::ImageCaptionModal(m) => format!("media_studio:img_cap:{m}"),
            Self::Rotate90(m) => format!("media_studio:rot90:{m}"),
            Self::FlipH(m) => format!("media_studio:flip_h:{m}"),
            Self::Grayscale(m) => format!("media_studio:gray:{m}"),
            Self::Collage(m) => format!("media_studio:collage:{m}"),
            Self::ShareTranscript(tok) => format!("media_studio:share_tx:{tok}"),
        }
    }

    pub fn parse(action: &str) -> Option<Self> {
        let (kind, raw_id) = action.split_once(':')?;
        if kind == "share_tx" {
            return Some(Self::ShareTranscript(raw_id.parse().ok()?));
        }
        let msg_id = raw_id.parse::<u64>().ok().filter(|&id| id > 0)?;
        match kind {
            "gif" => Some(Self::MakeGif(msg_id)),
            "gif_cap" => Some(Self::GifCaptionModal(msg_id)),
            "vid_edit" => Some(Self::VideoEditModal(msg_id)),
            "mute" => Some(Self::MuteVideo(msg_id)),
            "tx" => Some(Self::Transcribe(msg_id)),
            "aud15" => Some(Self::AudioSpeed15(msg_id)),
            "aud20" => Some(Self::AudioSpeed20(msg_id)),
            "aud_edit" => Some(Self::AudioEditModal(msg_id)),
            "img_cap" => Some(Self::ImageCaptionModal(msg_id)),
            "rot90" => Some(Self::Rotate90(msg_id)),
            "flip_h" => Some(Self::FlipH(msg_id)),
            "gray" => Some(Self::Grayscale(msg_id)),
            "collage" => Some(Self::Collage(msg_id)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DetectedMedia {
    videos: usize,
    audio: usize,
    images: usize,
}

impl DetectedMedia {
    fn from_message(msg: &Message) -> Self {
        let videos = message_media_urls(msg, MediaOp::VideoToGif).len();
        let audio = message_media_urls(msg, MediaOp::EditAudio).len();
        let images = message_media_urls(msg, MediaOp::EditImage).len();
        Self {
            videos,
            audio,
            images,
        }
    }

    fn is_empty(self) -> bool {
        self.videos == 0 && self.audio == 0 && self.images == 0
    }
}

async fn open_menu(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let msg = ctx
        .target_message()
        .context("Media Studio used without a target message")?
        .clone();
    let detected = DetectedMedia::from_message(&msg);
    if detected.is_empty() {
        return Err(user_error(
            "This message has no video, GIF, audio/voice note, or image attachment for Media Studio.",
        ));
    }
    let card = build_menu_card(msg.id.get(), detected);
    ctx.send(card).await?;
    Ok(())
}

fn build_menu_card(msg_id: u64, detected: DetectedMedia) -> Draft {
    let mut kinds = Vec::new();
    if detected.videos > 0 {
        kinds.push(format!("🎬 {}", count(detected.videos, "video/GIF")));
    } else if detected.audio > 0 {
        kinds.push(format!("🎵 {}", count(detected.audio, "audio clip")));
    }
    if detected.images > 0 {
        kinds.push(format!("🖼️ {}", count(detected.images, "image")));
    }

    let header = format!(
        "## 🎬 Media Studio\n\
         Detected {} on that message — pick a quick action below.\n\
         -# Edits run on the media worker ($0 AI cost) and post cleanly to this channel. Transcribe replies privately with a Share button.",
        kinds.join(" · "),
    );

    let mut children = vec![v2_text(header), v2_separator()];

    if detected.videos > 0 {
        children.push(buttons([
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
            button(
                AppAction::MuteVideo(msg_id).custom_id(),
                "Mute",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("🔇")),
            button(
                AppAction::Transcribe(msg_id).custom_id(),
                "Transcribe",
                ButtonStyle::Success,
            )
            .emoji(emoji("📝")),
        ]));
    } else if detected.audio > 0 {
        children.push(buttons([
            button(
                AppAction::Transcribe(msg_id).custom_id(),
                "Transcribe",
                ButtonStyle::Primary,
            )
            .emoji(emoji("📝")),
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
        ]));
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

    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT), children)])
        .allowed_mentions(no_pings())
}

fn status_card(title: &str, body: &str) -> Draft {
    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(
            Some(ACCENT),
            vec![v2_text(format!("## {title}\n{body}"))],
        )])
        .allowed_mentions(no_pings())
}

fn transcript_card(text: &str, share_token: Option<u32>, shared: bool) -> Draft {
    let clipped = shorten(text.trim(), 3400);
    let mut children = vec![v2_text(format!("## 📝 Transcript\n{clipped}"))];
    if let Some(tok) = share_token {
        children.push(v2_separator());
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
        children.push(buttons([btn]));
    }
    Draft::new()
        .v2()
        .ephemeral()
        .components(vec![v2_container(Some(ACCENT), children)])
        .allowed_mentions(no_pings())
}

pub async fn on_component(ctx: &BotCtx, i: &ComponentInteraction, action_str: &str) -> Result<()> {
    let Some(action) = AppAction::parse(action_str) else {
        return Ok(());
    };

    match action {
        AppAction::GifCaptionModal(msg_id) => {
            let modal = Modal::new(
                AppAction::GifCaptionModal(msg_id).custom_id(),
                "GIF + Caption",
            )
            .input(
                "Top text (optional)",
                TextBox::short("top_text")
                    .placeholder("WHEN THE BUILD PASSES")
                    .max_length(120)
                    .required(false),
            )
            .input(
                "Bottom text (optional)",
                TextBox::short("bottom_text")
                    .placeholder("ON THE FIRST TRY")
                    .max_length(120)
                    .required(false),
            )
            .input(
                "Start second (optional, default 0)",
                TextBox::short("start")
                    .placeholder("e.g. 2.5")
                    .max_length(16)
                    .required(false),
            )
            .input(
                "Duration seconds (optional, max 15)",
                TextBox::short("duration")
                    .placeholder("e.g. 6")
                    .max_length(16)
                    .required(false),
            );
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::VideoEditModal(msg_id) => {
            let modal = Modal::new(
                AppAction::VideoEditModal(msg_id).custom_id(),
                "Trim / Speed Video",
            )
            .input(
                "Start second (optional, default 0)",
                TextBox::short("start")
                    .placeholder("e.g. 1.5")
                    .max_length(16)
                    .required(false),
            )
            .input(
                "Duration seconds (optional, max 60)",
                TextBox::short("duration")
                    .placeholder("e.g. 10")
                    .max_length(16)
                    .required(false),
            )
            .input(
                "Speed (optional, 0.25 to 4.0)",
                TextBox::short("speed")
                    .placeholder("e.g. 2.0")
                    .max_length(16)
                    .required(false),
            )
            .input(
                "Mute audio? (yes / no)",
                TextBox::short("mute")
                    .placeholder("no")
                    .max_length(8)
                    .required(false),
            );
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::AudioEditModal(msg_id) => {
            let modal = Modal::new(AppAction::AudioEditModal(msg_id).custom_id(), "Edit Audio")
                .input(
                    "Start second (optional, default 0)",
                    TextBox::short("start")
                        .placeholder("e.g. 0")
                        .max_length(16)
                        .required(false),
                )
                .input(
                    "Duration seconds (optional, max 180)",
                    TextBox::short("duration")
                        .placeholder("e.g. 15")
                        .max_length(16)
                        .required(false),
                )
                .input(
                    "Speed (optional, 0.5 to 3.0)",
                    TextBox::short("speed")
                        .placeholder("e.g. 1.5")
                        .max_length(16)
                        .required(false),
                )
                .input(
                    "Volume dB (optional, -24 to +18)",
                    TextBox::short("volume_db")
                        .placeholder("e.g. 6")
                        .max_length(16)
                        .required(false),
                );
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::ImageCaptionModal(msg_id) => {
            let modal = Modal::new(
                AppAction::ImageCaptionModal(msg_id).custom_id(),
                "Meme Caption",
            )
            .input(
                "Top text",
                TextBox::short("top_text")
                    .placeholder("TOP TEXT")
                    .max_length(140)
                    .required(false),
            )
            .input(
                "Bottom text",
                TextBox::short("bottom_text")
                    .placeholder("BOTTOM TEXT")
                    .max_length(140)
                    .required(false),
            );
            i.create_response(ctx, Response::Modal(modal)).await
        }
        AppAction::ShareTranscript(token) => handle_share_transcript(ctx, i, token).await,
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
                    i.edit_response(ctx, transcript_card(&text, Some(tok), false))
                        .await?;
                }
                Err(err) => {
                    i.edit_response(
                        ctx,
                        status_card("⚠️ Couldn't Transcribe", &format!("{err:#}")),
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
                "🎞️ Making GIF…",
                false,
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
                "🔇 Muting video…",
                false,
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
                "⏩ Speeding up audio (1.5×)…",
                false,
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
                "⚡ Speeding up audio (2×)…",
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
                "🔄 Rotating image 90°…",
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
                "🪞 Flipping image…",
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
                "🖤 Applying grayscale…",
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
                "🧩 Building collage…",
                true,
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

    let (msg_id, op, args, label) = match action {
        AppAction::GifCaptionModal(msg_id) => {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("video_to_gif"));
            insert_opt_str(&inputs, "top_text", &mut obj);
            insert_opt_str(&inputs, "bottom_text", &mut obj);
            insert_opt_f64(&inputs, "start", &mut obj)?;
            insert_opt_f64(&inputs, "duration", &mut obj)?;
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
            (msg_id, MediaOp::EditAudio, Value::Object(obj), "audio")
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
    i.defer_ephemeral(ctx).await?;

    match run_edit_and_post(
        ctx,
        i.channel_id,
        MessageId::new(msg_id),
        i.user.id,
        op,
        payload_map,
        out_ext,
        false,
    )
    .await
    {
        Ok(processed) => {
            let kb = processed.data.len() / 1024;
            i.edit_response(
                ctx,
                status_card(
                    "✅ Done!",
                    &format!("Posted `{}` ({kb} KB) to this channel.", processed.out_name),
                ),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                status_card(&format!("⚠️ Couldn't Edit {label}"), &format!("{err:#}")),
            )
            .await?;
        }
    }
    Ok(())
}

async fn run_quick_edit_component(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    msg_id: u64,
    op: MediaOp,
    args: Value,
    working_title: &str,
    want_multiple: bool,
) -> Result<()> {
    let (payload_map, out_ext) = validate_edit_media_params(op, &args).map_err(user_error)?;
    i.create_response(
        ctx,
        Response::UpdateMessage(status_card(working_title, "Processing on media worker…")),
    )
    .await?;

    match run_edit_and_post(
        ctx,
        i.channel_id,
        MessageId::new(msg_id),
        i.user.id,
        op,
        payload_map,
        out_ext,
        want_multiple,
    )
    .await
    {
        Ok(processed) => {
            let kb = processed.data.len() / 1024;
            i.edit_response(
                ctx,
                status_card(
                    "✅ Done!",
                    &format!("Posted `{}` ({kb} KB) to this channel.", processed.out_name),
                ),
            )
            .await?;
        }
        Err(err) => {
            i.edit_response(
                ctx,
                status_card("⚠️ Media Edit Failed", &format!("{err:#}")),
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_edit_and_post(
    ctx: &BotCtx,
    channel: ChannelId,
    target_msg_id: MessageId,
    requester: UserId,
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

    let guild = ctx.cache.channel(channel).and_then(|c| c.guild_id);
    let max_output_bytes = ctx.upload_limit(guild);
    let processed = execute_edit_media_for_sources(
        &settings,
        &runner,
        channel,
        op,
        payload_map,
        out_ext,
        &sources,
        max_output_bytes,
    )
    .await?;

    let caption = format!("-# Made by <@{requester}> via Media Studio");
    Draft::new()
        .content(caption)
        .reply_to(target_msg_id)
        .allowed_mentions(no_pings())
        .file(&processed.out_name, processed.data.clone())
        .send(&ctx.http, channel)
        .await
        .context("posting processed media to channel")?;

    Ok(processed)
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

    let is_video = matches!(ext.as_str(), "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v");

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
                    data: audio_bytes,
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
        let Some(item) = cache.get_mut(&token) else {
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
            return Err(err);
        }
    }

    i.create_response(
        ctx,
        Response::UpdateMessage(transcript_card(&text, Some(token), true)),
    )
    .await?;
    Ok(())
}

fn store_transcript(
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    text: String,
) -> u32 {
    let mut cache = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_CACHED_TRANSCRIPTS
        && let Some(&oldest_key) = cache.keys().next()
    {
        cache.remove(&oldest_key);
    }
    let token = fastrand::u32(1..=u32::MAX);
    cache.insert(
        token,
        CachedTranscript {
            user_id,
            channel_id,
            target_message,
            text,
            shared: false,
        },
    );
    token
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

fn insert_opt_f64(
    inputs: &HashMap<&str, &str>,
    key: &str,
    obj: &mut serde_json::Map<String, Value>,
) -> Result<()> {
    if let Some(raw) = inputs.get(key).copied().filter(|s| !s.is_empty()) {
        let num: f64 = raw
            .parse()
            .map_err(|_| user_error(format!("`{key}` must be a number (got '{raw}').")))?;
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
            AppAction::ImageCaptionModal(12345),
            AppAction::Rotate90(12345),
            AppAction::FlipH(12345),
            AppAction::Grayscale(12345),
            AppAction::Collage(12345),
            AppAction::ShareTranscript(999),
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
        let video_card = build_menu_card(
            555,
            DetectedMedia {
                videos: 1,
                audio: 1,
                images: 0,
            },
        );
        assert!(video_card.content.is_none());
        assert!(video_card.embeds.is_none());
        let flags = video_card.flags.unwrap();
        assert!(flags.contains(MessageFlags::IS_COMPONENTS_V2));
        assert!(flags.contains(MessageFlags::EPHEMERAL));
        let Component::Container(c) = &video_card.components.as_ref().unwrap()[0] else {
            panic!("expected V2 Container");
        };
        // Header + separator + 1 video action row (5 buttons).
        assert_eq!(c.components.len(), 3);
        let Component::ActionRow(row) = &c.components[2] else {
            panic!("expected ActionRow");
        };
        assert_eq!(row.components.len(), 5);

        // Multi-image message includes Collage button (5 buttons).
        let collage_card = build_menu_card(
            555,
            DetectedMedia {
                videos: 0,
                audio: 0,
                images: 3,
            },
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
    fn yes_no_parsing() {
        assert!(parse_yes_no("yes").unwrap());
        assert!(parse_yes_no("TRUE").unwrap());
        assert!(!parse_yes_no("no").unwrap());
        assert!(!parse_yes_no("0").unwrap());
        assert!(parse_yes_no("maybe").is_err());
    }
}
