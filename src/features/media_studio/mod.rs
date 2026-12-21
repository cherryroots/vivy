//! Media Studio (`media_studio`): right-click `Apps → Media Studio` quick actions for
//! video-to-GIF, video/audio/image editing, multi-image collages, and transcription.
//!
//! Executes `scripts/media_studio.py` inside the offline gVisor sandbox (`vivy-sandboxd`)
//! whenever available so untrusted media decoding (`ffmpeg`, `ffprobe`, Pillow) is fully
//! syscall-isolated, falling back to `crate::util::mujoco::run_script` in dev environments
//! without `vivy-sandboxd`. Chat media/chart requests go through the general `sandbox` tools.

mod apps;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use futures::stream::{self, StreamExt as _};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::core::{
    BotCtx, Command, ComponentInteraction, Feature, ModalInteraction, Result, user_error,
};
use crate::util::discord::{ChannelId, Message};
use crate::util::media;
use crate::util::mujoco::{self, Runner};
use crate::util::sandbox::{InputSource, Language, RunRequest, SandboxClient};

const MEDIA_SCRIPT: &str = "scripts/media_studio.py";

/// Default wall-clock timeout for media processing scripts.
pub const DEFAULT_TIMEOUT_SECS: u64 = 90;
/// Default maximum size of a single downloaded Discord attachment (200 MB).
pub const DEFAULT_MAX_INPUT_BYTES: usize = 200 * 1024 * 1024;
/// Cumulative byte cap across all downloaded inputs in one edit call (500 MB).
pub const MAX_TOTAL_INPUT_BYTES: usize = 500 * 1024 * 1024;
/// Download timeout for Discord CDN attachments.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(90);
/// Maximum input images allowed in a collage.
const MAX_COLLAGE_INPUTS: usize = 6;

/// `[features.media_studio]` settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Fallback Python executable when `vivy-sandboxd` is not running (e.g. local dev).
    /// Left out, uses `VIVY_MUJOCO_PYTHON` from the environment or `"python3"`.
    pub python: Option<String>,
    /// Run `media_studio.py` inside the offline gVisor sandbox when `vivy-sandboxd` is present.
    pub use_sandbox: bool,
    /// Optional override path to the `vivy-sandboxd` Unix socket.
    pub sandbox_socket: Option<String>,
    /// Maximum seconds a media job may run before being killed.
    pub timeout_secs: u64,
    /// Maximum bytes allowed per downloaded Discord input attachment.
    pub max_input_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            python: None,
            use_sandbox: true,
            sandbox_socket: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaOp {
    VideoToGif,
    EditVideo,
    EditAudio,
    EditImage,
    AudioVisualizer,
    BurnSubtitles,
}

impl MediaOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::VideoToGif => "video_to_gif",
            Self::EditVideo => "edit_video",
            Self::EditAudio => "edit_audio",
            Self::EditImage => "edit_image",
            Self::AudioVisualizer => "audio_visualizer",
            Self::BurnSubtitles => "burn_subtitles",
        }
    }

    fn max_inputs(self) -> usize {
        match self {
            Self::EditImage => MAX_COLLAGE_INPUTS,
            Self::VideoToGif
            | Self::EditVideo
            | Self::EditAudio
            | Self::AudioVisualizer
            | Self::BurnSubtitles => 1,
        }
    }

    fn kind_label(self) -> &'static str {
        match self {
            Self::VideoToGif | Self::EditVideo => "video or GIF",
            Self::EditAudio | Self::AudioVisualizer => "audio or video",
            Self::BurnSubtitles => "video",
            Self::EditImage => "image",
        }
    }
}

/// Validates that `raw_url` is strictly an HTTPS Discord CDN URL (`cdn.discordapp.com` or
/// `media.discordapp.net`), blocking SSRF against arbitrary hosts, private networks, and LAN IPs.
pub fn validate_discord_cdn_url(raw_url: &str) -> std::result::Result<Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("URL is empty".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid URL: {err}"))?;
    if parsed.scheme() != "https" {
        return Err("only https:// Discord CDN URLs are allowed".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain credentials".to_string());
    }
    if let Some(port) = parsed.port()
        && port != 443
    {
        return Err(format!("non-standard port {port} is not allowed"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL is missing a host".to_string())?;
    let host_lower = host.to_ascii_lowercase();
    if !matches!(
        host_lower.as_str(),
        "cdn.discordapp.com" | "media.discordapp.net"
    ) {
        return Err(format!(
            "host '{host}' is not allowed (only cdn.discordapp.com and media.discordapp.net)"
        ));
    }
    // Defense in depth: also run the shared public-address URL check.
    media::check_url(trimmed)?;
    Ok(parsed)
}

/// Redirect policy that re-validates every redirect hop against [`validate_discord_cdn_url`],
/// preventing off-domain redirects or HTTPS-to-HTTP downgrades.
fn cdn_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if let Err(err) = validate_discord_cdn_url(attempt.url().as_str()) {
            attempt.error(format!("redirect blocked: {err}"))
        } else {
            attempt.follow()
        }
    })
}

static DISCORD_CDN_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::util::http::safe_client_builder(cdn_redirect_policy())
        .build()
        .expect("building Discord CDN download client")
});

async fn fetch_with_cap(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let response = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await?
        .error_for_status()?;
    crate::util::http::read_bounded(response, max_bytes).await
}

/// Downloads a Discord CDN URL using the dedicated redirect-safe, `no_proxy()` client.
async fn download_discord_cdn(url: &str, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    validate_discord_cdn_url(url).map_err(anyhow::Error::msg)?;
    fetch_with_cap(&DISCORD_CDN_CLIENT, url, max_bytes).await
}

/// Computes the per-file byte limit for the next input given the per-file max and cumulative total.
fn next_input_byte_cap(
    max_per_file: usize,
    total_downloaded: usize,
    total_cap: usize,
) -> std::result::Result<usize, String> {
    let remaining = total_cap.saturating_sub(total_downloaded);
    if remaining == 0 {
        return Err(format!(
            "Total downloaded input size exceeds the {} MB cumulative limit.",
            total_cap / (1024 * 1024)
        ));
    }
    Ok(max_per_file.min(remaining))
}

/// Extracts a safe lowercase ASCII file extension from a filename or URL path, if present.
fn extract_ext(name_or_url: &str) -> Option<String> {
    let path_part = Url::parse(name_or_url)
        .ok()
        .map(|u| u.path().to_string())
        .unwrap_or_else(|| {
            name_or_url
                .split('?')
                .next()
                .unwrap_or(name_or_url)
                .to_string()
        });
    let ext = Path::new(&path_part)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

fn default_input_ext(op: MediaOp) -> &'static str {
    match op {
        MediaOp::VideoToGif | MediaOp::EditVideo | MediaOp::BurnSubtitles => "mp4",
        MediaOp::EditAudio | MediaOp::AudioVisualizer => "mp3",
        MediaOp::EditImage => "png",
    }
}

fn attachment_matches_op(op: MediaOp, content_type: Option<&str>, name_or_url: &str) -> bool {
    let mime = content_type
        .and_then(|t| t.split(';').next())
        .map(|t| t.trim().to_ascii_lowercase());
    let ext = extract_ext(name_or_url);

    match op {
        MediaOp::VideoToGif | MediaOp::EditVideo => {
            if let Some(m) = mime.as_deref()
                && (m.starts_with("video/") || m == "image/gif")
            {
                return true;
            }
            matches!(
                ext.as_deref(),
                Some("mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v" | "gif")
            )
        }
        MediaOp::BurnSubtitles => {
            if let Some(m) = mime.as_deref()
                && m.starts_with("video/")
            {
                return true;
            }
            matches!(
                ext.as_deref(),
                Some("mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v")
            )
        }
        MediaOp::EditAudio | MediaOp::AudioVisualizer => {
            if let Some(m) = mime.as_deref()
                && (m.starts_with("audio/") || m.starts_with("video/"))
            {
                return true;
            }
            matches!(
                ext.as_deref(),
                Some(
                    "mp3"
                        | "ogg"
                        | "opus"
                        | "wav"
                        | "flac"
                        | "m4a"
                        | "aac"
                        | "mp4"
                        | "mov"
                        | "webm"
                )
            )
        }
        MediaOp::EditImage => {
            if let Some(m) = mime.as_deref()
                && m.starts_with("image/")
            {
                return true;
            }
            matches!(
                ext.as_deref(),
                Some("png" | "jpg" | "jpeg" | "webp" | "bmp" | "tif" | "tiff" | "gif")
            )
        }
    }
}

/// Pulls matching Discord CDN media URLs `(url, ext)` from a single Discord message.
fn message_media_urls(msg: &Message, op: MediaOp) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for att in &msg.attachments {
        if !attachment_matches_op(op, att.content_type.as_deref(), &att.filename)
            && !attachment_matches_op(op, att.content_type.as_deref(), &att.url)
        {
            continue;
        }
        if validate_discord_cdn_url(&att.url).is_ok() && seen.insert(att.url.clone()) {
            let ext = extract_ext(&att.filename)
                .or_else(|| extract_ext(&att.url))
                .unwrap_or_else(|| default_input_ext(op).to_string());
            out.push((att.url.clone(), ext));
        }
    }

    for embed in &msg.embeds {
        if matches!(
            op,
            MediaOp::VideoToGif
                | MediaOp::EditVideo
                | MediaOp::EditAudio
                | MediaOp::AudioVisualizer
                | MediaOp::BurnSubtitles
        ) && let Some(video) = &embed.video
        {
            let candidate = video.proxy_url.as_deref().or(video.url.as_deref());
            if let Some(url) = candidate
                && validate_discord_cdn_url(url).is_ok()
                && seen.insert(url.to_string())
            {
                let ext = extract_ext(url).unwrap_or_else(|| "mp4".to_string());
                out.push((url.to_string(), ext));
            }
        }
        if op == MediaOp::EditImage
            && let Some(image) = &embed.image
        {
            let candidate = image.proxy_url.as_deref().unwrap_or(&image.url);
            if validate_discord_cdn_url(candidate).is_ok() && seen.insert(candidate.to_string()) {
                let ext = extract_ext(candidate)
                    .or_else(|| extract_ext(&image.url))
                    .unwrap_or_else(|| "png".to_string());
                out.push((candidate.to_string(), ext));
            }
        }
    }

    out
}

/// Validates and builds the JSON payload for `edit_media` (without file paths yet).
fn validate_edit_media_params(
    op: MediaOp,
    args: &Value,
) -> std::result::Result<(serde_json::Map<String, Value>, &'static str), String> {
    let mut map = serde_json::Map::new();
    map.insert("op".into(), json!(op.as_str()));

    if let Some(v) = args.get("start").and_then(Value::as_f64) {
        if !v.is_finite() || v < 0.0 {
            return Err("`start` must be a non-negative finite number".to_string());
        }
        map.insert("start".into(), json!(v));
    }

    if let Some(raw_dur) = args.get("duration")
        && !raw_dur.is_null()
    {
        let v = raw_dur
            .as_f64()
            .filter(|f| f.is_finite() && *f > 0.0)
            .ok_or_else(|| "`duration` must be a positive finite number".to_string())?;
        if op == MediaOp::AudioVisualizer {
            if !(0.5..=60.0).contains(&v) {
                return Err(
                    "`duration` for audio_visualizer must be between 0.5 and 60.0".to_string(),
                );
            }
            map.insert("duration".into(), json!(v));
        } else {
            let max_dur = match op {
                MediaOp::VideoToGif => 15.0,
                MediaOp::EditVideo => 60.0,
                MediaOp::EditAudio => 180.0,
                MediaOp::EditImage | MediaOp::BurnSubtitles | MediaOp::AudioVisualizer => 0.0,
            };
            if max_dur > 0.0 {
                map.insert("duration".into(), json!(v.clamp(0.2, max_dur)));
            }
        }
    }

    let out_ext = match op {
        MediaOp::VideoToGif => {
            if let Some(fps) = args.get("fps").and_then(Value::as_u64) {
                map.insert("fps".into(), json!(fps.clamp(8, 24)));
            }
            if let Some(w) = args.get("width").and_then(Value::as_u64) {
                let even_w = (w.clamp(200, 640)) & !1;
                map.insert("width".into(), json!(even_w));
            }
            copy_caption_fields(args, &mut map);
            "gif"
        }
        MediaOp::EditVideo => {
            if let Some(speed) = args.get("speed").and_then(Value::as_f64) {
                if !speed.is_finite() || !(0.25..=4.0).contains(&speed) {
                    return Err("`speed` for edit_video must be between 0.25 and 4.0".to_string());
                }
                map.insert("speed".into(), json!(speed));
            }
            if let Some(w) = args.get("width").and_then(Value::as_u64) {
                let even_w = (w.clamp(128, 1280)) & !1;
                map.insert("width".into(), json!(even_w));
            }
            if let Some(mute) = args.get("mute").and_then(Value::as_bool) {
                map.insert("mute".into(), json!(mute));
            }
            copy_caption_fields(args, &mut map);
            "mp4"
        }
        MediaOp::EditAudio => {
            if let Some(speed) = args.get("speed").and_then(Value::as_f64) {
                if !speed.is_finite() || !(0.5..=3.0).contains(&speed) {
                    return Err("`speed` for edit_audio must be between 0.5 and 3.0".to_string());
                }
                map.insert("speed".into(), json!(speed));
            }
            if let Some(db) = args.get("volume_db").and_then(Value::as_f64) {
                if !db.is_finite() || !(-24.0..=18.0).contains(&db) {
                    return Err("`volume_db` must be between -24 and +18".to_string());
                }
                map.insert("volume_db".into(), json!(db));
            }
            if let Some(fi) = args.get("fade_in").and_then(Value::as_f64) {
                if !fi.is_finite() || fi < 0.0 {
                    return Err("`fade_in` must be non-negative".to_string());
                }
                map.insert("fade_in".into(), json!(fi.min(30.0)));
            }
            if let Some(fo) = args.get("fade_out").and_then(Value::as_f64) {
                if !fo.is_finite() || fo < 0.0 {
                    return Err("`fade_out` must be non-negative".to_string());
                }
                map.insert("fade_out".into(), json!(fo.min(30.0)));
            }
            if let Some(raw_preset) = args.get("preset")
                && !raw_preset.is_null()
            {
                let p = raw_preset
                    .as_str()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .ok_or_else(|| "`preset` must be a string".to_string())?;
                if !p.is_empty() {
                    if !matches!(
                        p.as_str(),
                        "normalize"
                            | "voice_clean"
                            | "bass_boost"
                            | "reverb"
                            | "nightcore"
                            | "slowed_reverb"
                    ) {
                        return Err(format!(
                            "unsupported audio `preset` '{p}' (expected normalize, voice_clean, bass_boost, reverb, nightcore, or slowed_reverb)"
                        ));
                    }
                    map.insert("preset".into(), json!(p));
                }
            }
            let fmt = match args
                .get("format")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None | Some("") | Some("mp3") => "mp3",
                Some("ogg") => "ogg",
                Some(other) => {
                    return Err(format!(
                        "unsupported audio `format` '{other}' (use 'mp3' or 'ogg')"
                    ));
                }
            };
            map.insert("format".into(), json!(fmt));
            fmt
        }
        MediaOp::EditImage => {
            if let Some(resize) = args.get("resize").and_then(Value::as_u64) {
                map.insert("resize".into(), json!(resize.clamp(64, 2048)));
            }
            if let Some(crop) = args.get("crop_box") {
                let arr = crop
                    .as_array()
                    .filter(|a| a.len() == 4)
                    .ok_or_else(|| "`crop_box` must be [x0, y0, x1, y1] in 0..1".to_string())?;
                let vals: Vec<f64> = arr
                    .iter()
                    .map(|v| v.as_f64().filter(|f| f.is_finite()))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| "`crop_box` values must be finite numbers".to_string())?;
                if !(0.0 <= vals[0]
                    && vals[0] < vals[2]
                    && vals[2] <= 1.0
                    && 0.0 <= vals[1]
                    && vals[1] < vals[3]
                    && vals[3] <= 1.0)
                {
                    return Err(
                        "`crop_box` must satisfy 0 <= x0 < x1 <= 1 and 0 <= y0 < y1 <= 1"
                            .to_string(),
                    );
                }
                map.insert("crop_box".into(), json!(vals));
            }
            if let Some(deg) = args.get("rotate_deg").and_then(Value::as_i64) {
                if !matches!(deg, 0 | 90 | 180 | 270) {
                    return Err("`rotate_deg` must be 0, 90, 180, or 270".to_string());
                }
                map.insert("rotate_deg".into(), json!(deg));
            }
            if let Some(flip) = args.get("flip").and_then(Value::as_str).map(str::trim)
                && !flip.is_empty()
            {
                let f = flip.to_ascii_lowercase();
                if !matches!(f.as_str(), "h" | "v") {
                    return Err("`flip` must be 'h' or 'v'".to_string());
                }
                map.insert("flip".into(), json!(f));
            }
            if let Some(gray) = args.get("grayscale").and_then(Value::as_bool) {
                map.insert("grayscale".into(), json!(gray));
            }
            if let Some(layout) = args.get("layout").and_then(Value::as_str).map(str::trim)
                && !layout.is_empty()
            {
                let l = layout.to_ascii_lowercase();
                if !matches!(l.as_str(), "horizontal" | "vertical" | "grid") {
                    return Err("`layout` must be 'horizontal', 'vertical', or 'grid'".to_string());
                }
                map.insert("layout".into(), json!(l));
            }
            if let Some(pad) = args.get("padding").and_then(Value::as_u64) {
                map.insert("padding".into(), json!(pad.clamp(0, 64)));
            }
            copy_caption_fields(args, &mut map);

            let fmt = match args
                .get("format")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None | Some("") | Some("png") => "png",
                Some("jpg") | Some("jpeg") => "jpg",
                Some(other) => {
                    return Err(format!(
                        "unsupported image `format` '{other}' (use 'png' or 'jpg')"
                    ));
                }
            };
            map.insert("format".into(), json!(fmt));
            fmt
        }
        MediaOp::AudioVisualizer => {
            let style = match args.get("style") {
                None | Some(Value::Null) => "waveform".to_string(),
                Some(raw) => {
                    let s = raw
                        .as_str()
                        .map(|v| v.trim().to_ascii_lowercase())
                        .ok_or_else(|| "`style` must be a string".to_string())?;
                    if s.is_empty() {
                        "waveform".to_string()
                    } else if matches!(s.as_str(), "waveform" | "spectrum" | "bars" | "scope") {
                        s
                    } else {
                        return Err(format!(
                            "unsupported visualizer `style` '{s}' (use waveform, spectrum, bars, or scope)"
                        ));
                    }
                }
            };
            map.insert("style".into(), json!(style));

            let theme = match args.get("theme") {
                None | Some(Value::Null) => "teal".to_string(),
                Some(raw) => {
                    let t = raw
                        .as_str()
                        .map(|v| v.trim().to_ascii_lowercase())
                        .ok_or_else(|| "`theme` must be a string".to_string())?;
                    if t.is_empty() {
                        "teal".to_string()
                    } else if matches!(t.as_str(), "teal" | "blurple" | "sunset" | "mono") {
                        t
                    } else {
                        return Err(format!(
                            "unsupported visualizer `theme` '{t}' (use teal, blurple, sunset, or mono)"
                        ));
                    }
                }
            };
            map.insert("theme".into(), json!(theme));

            if let Some(title) = args.get("title").and_then(Value::as_str).map(str::trim)
                && !title.is_empty()
            {
                map.insert("title".into(), json!(crate::util::shorten(title, 100)));
            }
            if let Some(sub) = args.get("subtitle").and_then(Value::as_str).map(str::trim)
                && !sub.is_empty()
            {
                map.insert("subtitle".into(), json!(crate::util::shorten(sub, 140)));
            }
            if let Some(res) = args.get("resolution")
                && !res.is_null()
            {
                let r = res
                    .as_str()
                    .map(|v| v.trim().to_ascii_lowercase())
                    .ok_or_else(|| "`resolution` must be a string".to_string())?;
                if !r.is_empty() {
                    let norm = match r.as_str() {
                        "480p" | "854x480" => "854x480",
                        "720p" | "1280x720" => "1280x720",
                        _ => {
                            return Err(
                                "`resolution` must be '854x480' (480p) or '1280x720' (720p)"
                                    .to_string(),
                            );
                        }
                    };
                    map.insert("resolution".into(), json!(norm));
                }
            } else if let Some(w) = args.get("width")
                && !w.is_null()
            {
                let width = w
                    .as_u64()
                    .ok_or_else(|| "`width` must be 854 or 1280".to_string())?;
                if !matches!(width, 854 | 1280) {
                    return Err("visualizer `width` must be 854 or 1280".to_string());
                }
                map.insert("width".into(), json!(width));
            }
            "mp4"
        }
        MediaOp::BurnSubtitles => {
            let style = match args.get("style") {
                None | Some(Value::Null) => "clean".to_string(),
                Some(raw) => {
                    let s = raw
                        .as_str()
                        .map(|v| v.trim().to_ascii_lowercase())
                        .ok_or_else(|| "`style` must be a string".to_string())?;
                    if s.is_empty() {
                        "clean".to_string()
                    } else if matches!(s.as_str(), "clean" | "box" | "bold_yellow") {
                        s
                    } else {
                        return Err(format!(
                            "unsupported subtitle `style` '{s}' (use clean, box, or bold_yellow)"
                        ));
                    }
                }
            };
            map.insert("style".into(), json!(style));

            let cues = args
                .get("cues")
                .and_then(Value::as_array)
                .ok_or_else(|| "`cues` must be an array of 1..=200 cue objects".to_string())?;
            if cues.is_empty() || cues.len() > 200 {
                return Err("`cues` must contain between 1 and 200 cues".to_string());
            }
            let mut validated_cues = Vec::with_capacity(cues.len());
            for (idx, cue) in cues.iter().enumerate() {
                let obj = cue
                    .as_object()
                    .ok_or_else(|| format!("cues[{idx}] must be an object"))?;
                let start = obj
                    .get("start")
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .ok_or_else(|| format!("cues[{idx}].start must be finite >= 0"))?;
                let end = obj
                    .get("end")
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite() && *f > start)
                    .ok_or_else(|| format!("cues[{idx}].end must be finite > start"))?;
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("cues[{idx}].text must be non-empty"))?;
                validated_cues.push(json!({
                    "start": start,
                    "end": end,
                    "text": text,
                }));
            }
            map.insert("cues".into(), Value::Array(validated_cues));
            "mp4"
        }
    };

    Ok((map, out_ext))
}

fn copy_caption_fields(args: &Value, map: &mut serde_json::Map<String, Value>) {
    if let Some(top) = args.get("top_text").and_then(Value::as_str).map(str::trim)
        && !top.is_empty()
    {
        map.insert("top_text".into(), json!(top));
    }
    if let Some(bot) = args
        .get("bottom_text")
        .and_then(Value::as_str)
        .map(str::trim)
        && !bot.is_empty()
    {
        map.insert("bottom_text".into(), json!(bot));
    }
}

pub struct MediaStudio;

#[async_trait]
impl Feature for MediaStudio {
    fn name(&self) -> &'static str {
        "media_studio"
    }

    fn commands(&self) -> Vec<Command> {
        vec![apps::media_studio_app()]
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<crate::core::Stat>> {
        let settings: Settings = ctx.config.feature("media_studio")?;
        let mode = if settings.use_sandbox {
            "gVisor sandbox"
        } else {
            "local"
        };
        Ok(vec![crate::core::Stat::new("Runner", mode)])
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        apps::on_component(ctx, interaction, action).await
    }

    async fn on_modal(
        &self,
        ctx: &BotCtx,
        interaction: &ModalInteraction,
        action: &str,
    ) -> Result<()> {
        apps::on_modal(ctx, interaction, action).await
    }
}

/// Processed media output returned by [`execute_edit_media_for_sources`].
struct ProcessedMedia {
    pub out_name: String,
    pub data: Vec<u8>,
}

/// Downloads validated Discord CDN `sources`, executes `scripts/media_studio.py` inside the
/// offline gVisor sandbox (or falls back to `mujoco::run_script` when `vivy-sandboxd` is not
/// present), and returns the validated output bytes.
#[allow(clippy::too_many_arguments)]
async fn execute_edit_media_for_sources(
    settings: &Settings,
    runner: &Runner,
    channel: ChannelId,
    op: MediaOp,
    payload_map: serde_json::Map<String, Value>,
    out_ext: &'static str,
    sources: &[(String, String)],
    max_output_bytes: usize,
) -> Result<ProcessedMedia> {
    let max_input = settings
        .max_input_bytes
        .clamp(1024 * 1024, MAX_TOTAL_INPUT_BYTES);

    let staged_inputs: Vec<(String, Vec<u8>)> = if sources.len() <= 1 {
        let mut out = Vec::with_capacity(sources.len());
        if let Some((url, ext)) = sources.first() {
            let cap = max_input.min(MAX_TOTAL_INPUT_BYTES);
            let bytes = download_discord_cdn(url, cap).await.map_err(|err| {
                warn!(%channel, url, "media_studio download failed: {err:#}");
                user_error(format!("Could not download attachment: {err:#}"))
            })?;
            out.push((format!("input_0.{ext}"), bytes));
        }
        out
    } else {
        let total_downloaded = Arc::new(AtomicUsize::new(0));
        let jobs = sources
            .iter()
            .cloned()
            .enumerate()
            .map(|(idx, (url, ext))| {
                let total_ref = Arc::clone(&total_downloaded);
                async move {
                    let prev = total_ref.load(Ordering::Relaxed);
                    let cap = next_input_byte_cap(max_input, prev, MAX_TOTAL_INPUT_BYTES)
                        .map_err(user_error)?;
                    let bytes = download_discord_cdn(&url, cap).await.map_err(|err| {
                        warn!(%channel, url, "media_studio download failed: {err:#}");
                        user_error(format!("Could not download attachment: {err:#}"))
                    })?;
                    let new_total = total_ref
                        .fetch_add(bytes.len(), Ordering::Relaxed)
                        .saturating_add(bytes.len());
                    if new_total > MAX_TOTAL_INPUT_BYTES {
                        return Err(user_error(format!(
                            "Total downloaded input size exceeds the {} MB cumulative limit.",
                            MAX_TOTAL_INPUT_BYTES / (1024 * 1024)
                        )));
                    }
                    Ok::<_, crate::core::Error>((idx, format!("input_{idx}.{ext}"), bytes))
                }
            });
        let results: Vec<Result<(usize, String, Vec<u8>)>> =
            stream::iter(jobs).buffer_unordered(4).collect().await;
        let mut ordered: Vec<Option<(String, Vec<u8>)>> = vec![None; sources.len()];
        for res in results {
            let (idx, name, data) = res?;
            ordered[idx] = Some((name, data));
        }
        ordered.into_iter().flatten().collect()
    };

    execute_edit_media_for_inputs(
        settings,
        runner,
        channel,
        op,
        payload_map,
        out_ext,
        staged_inputs,
        max_output_bytes,
    )
    .await
}

/// Executes `scripts/media_studio.py` for pre-downloaded `(filename, bytes)` inputs, streaming
/// `InputSource::Bytes` directly to `vivy-sandboxd` (writing temp files only on local fallback).
#[allow(clippy::too_many_arguments)]
async fn execute_edit_media_for_inputs(
    settings: &Settings,
    runner: &Runner,
    channel: ChannelId,
    op: MediaOp,
    mut payload_map: serde_json::Map<String, Value>,
    out_ext: &'static str,
    staged_inputs: Vec<(String, Vec<u8>)>,
    max_output_bytes: usize,
) -> Result<ProcessedMedia> {
    let input_count = staged_inputs.len();
    let out_name = match op {
        MediaOp::VideoToGif => "clip.gif".to_string(),
        MediaOp::EditVideo => "edited.mp4".to_string(),
        MediaOp::AudioVisualizer => "visualizer.mp4".to_string(),
        MediaOp::BurnSubtitles => "subtitled.mp4".to_string(),
        MediaOp::EditAudio => format!("edited.{out_ext}"),
        MediaOp::EditImage => {
            if input_count >= 2 {
                format!("collage.{out_ext}")
            } else {
                format!("edited.{out_ext}")
            }
        }
    };

    payload_map.insert("max_output_bytes".into(), json!(max_output_bytes));
    // Apps flow only returns output bytes to Discord and never reads probed width/height/duration.
    payload_map.insert("skip_output_probe".into(), json!(true));

    let sandbox = SandboxClient::from_config(settings.sandbox_socket.as_deref());
    let sandboxed = settings.use_sandbox && sandbox.is_configured_and_present();
    let (_res, data) = if sandboxed {
        run_media_studio_in_sandbox(
            &sandbox,
            settings.timeout_secs,
            op,
            payload_map,
            staged_inputs,
            &out_name,
        )
        .await
        .map_err(|err| {
            warn!(%channel, op = op.as_str(), "sandboxed media_studio failed: {err:#}");
            user_error(format!("Media processing failed: {err:#}"))
        })?
    } else {
        if settings.use_sandbox {
            warn!(
                %channel,
                socket = %sandbox.socket_path().display(),
                "vivy-sandboxd not found; falling back to local media_studio runner"
            );
        }
        let dir = tempfile::tempdir().context("creating temp dir for media_studio")?;
        let mut local_inputs = Vec::with_capacity(input_count);
        for (file_name, bytes) in staged_inputs {
            let dest = dir.path().join(&file_name);
            tokio::fs::write(&dest, bytes)
                .await
                .context("writing downloaded attachment to temp file")?;
            local_inputs.push(dest.to_string_lossy().into_owned());
        }
        let out_path = dir.path().join(&out_name);
        payload_map.insert("input_files".into(), json!(local_inputs));
        payload_map.insert(
            "output_file".into(),
            json!(out_path.to_string_lossy().as_ref()),
        );
        let payload = Value::Object(payload_map);
        let res = match mujoco::run_script(runner, MEDIA_SCRIPT, &payload).await {
            Ok(res) => res,
            Err(err) => {
                warn!(%channel, op = op.as_str(), "media_studio failed: {err:#}");
                return Err(user_error(format!("Media processing failed: {err:#}")));
            }
        };
        let data = tokio::fs::read(&out_path)
            .await
            .context("reading processed media output")?;
        (res, data)
    };

    if data.is_empty() {
        return Err(user_error("Processed media file was empty."));
    }
    if data.len() > max_output_bytes {
        return Err(user_error(format!(
            "Processed file is too large for Discord ({:.1} MiB; server cap is {} MiB). Try shorter duration or smaller width.",
            data.len() as f64 / (1024.0 * 1024.0),
            max_output_bytes / (1024 * 1024),
        )));
    }

    info!(
        %channel,
        op = op.as_str(),
        inputs = input_count,
        out_name,
        bytes = data.len(),
        sandboxed,
        "processed media"
    );

    Ok(ProcessedMedia { out_name, data })
}

async fn run_media_studio_in_sandbox(
    sandbox: &SandboxClient,
    timeout_secs: u64,
    op: MediaOp,
    mut payload_map: serde_json::Map<String, Value>,
    staged_inputs: Vec<(String, Vec<u8>)>,
    out_name: &str,
) -> anyhow::Result<(Value, Vec<u8>)> {
    let script = tokio::fs::read_to_string(MEDIA_SCRIPT)
        .await
        .with_context(|| format!("reading {MEDIA_SCRIPT}"))?;

    let container_inputs: Vec<String> = staged_inputs
        .iter()
        .map(|(name, _)| format!("/work/inputs/{name}"))
        .collect();
    payload_map.insert("input_files".into(), json!(container_inputs));
    payload_map.insert("output_file".into(), json!(format!("/work/out/{out_name}")));

    let fetch_outputs = vec![out_name.to_string()];
    let _ = op; // Apps flow only needs the primary output file; skip extra preview render.

    let inputs: Vec<InputSource> = staged_inputs
        .into_iter()
        .map(|(name, data)| InputSource::Bytes { name, data })
        .collect();

    let req = RunRequest {
        user_id: "media_studio_app".to_string(),
        workspace_id: None,
        language: Language::Python,
        code: script,
        stdin_text: Some(Value::Object(payload_map).to_string()),
        network: false,
        timeout_secs,
        inputs: Vec::new(),
        fetch_outputs,
        expect_page: false,
        request_id: None,
    };

    let result = sandbox.run(req, inputs).await?;
    if result.meta.timed_out {
        bail!("media processing timed out after {timeout_secs}s");
    }

    let parsed: Value = serde_json::from_str(result.meta.stdout.trim()).with_context(|| {
        format!(
            "parsing media_studio.py JSON (exit {}): stderr={}",
            result.meta.exit_code,
            result.meta.stderr.trim()
        )
    })?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown media processing error");
        bail!("{msg}");
    }

    let data = result
        .files
        .into_iter()
        .find(|f| f.path == out_name)
        .map(|f| f.data)
        .context("sandbox did not return expected media output")?;

    Ok((parsed, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_cdn_allowlist_accepts_only_discord_cdn_https() {
        assert!(
            validate_discord_cdn_url("https://cdn.discordapp.com/attachments/1/2/clip.mp4").is_ok()
        );
        assert!(
            validate_discord_cdn_url(
                "https://media.discordapp.net/attachments/1/2/photo.png?width=512"
            )
            .is_ok()
        );
        assert!(
            validate_discord_cdn_url("https://CDN.DISCORDAPP.COM/attachments/1/2/a.png").is_ok()
        );
    }

    #[test]
    fn discord_cdn_allowlist_rejects_ssrf_and_non_discord_urls() {
        let bad = [
            "",
            "http://cdn.discordapp.com/attachments/1/2/clip.mp4",
            "https://example.com/a.png",
            "https://cdn.discordapp.com.evil.com/a.png",
            "https://evil-cdn.discordapp.com/a.png",
            "https://127.0.0.1/secret",
            "https://100.64.0.1:8765/run",
            "https://192.168.1.1/admin",
            "https://[::1]/secret",
            "https://localhost/secret",
            "https://user:pass@cdn.discordapp.com/attachments/1/2/a.png",
            "https://cdn.discordapp.com:8443/attachments/1/2/a.png",
            "file:///etc/passwd",
        ];
        for url in bad {
            assert!(
                validate_discord_cdn_url(url).is_err(),
                "expected rejection for {url}"
            );
        }
    }

    #[test]
    fn edit_media_param_validation_enforces_bounds_and_enums() {
        // Valid video_to_gif clamps cleanly
        let (gif, ext) = validate_edit_media_params(
            MediaOp::VideoToGif,
            &json!({"start": 1.5, "duration": 99.0, "fps": 60, "width": 501, "top_text": "hi"}),
        )
        .unwrap();
        assert_eq!(ext, "gif");
        assert_eq!(gif["duration"], json!(15.0));
        assert_eq!(gif["fps"], json!(24));
        assert_eq!(gif["width"], json!(500));
        assert_eq!(gif["top_text"], json!("hi"));

        // Negative start rejected
        assert!(validate_edit_media_params(MediaOp::VideoToGif, &json!({"start": -1.0})).is_err());

        // Speed out of range rejected
        assert!(validate_edit_media_params(MediaOp::EditVideo, &json!({"speed": 5.0})).is_err());
        assert!(validate_edit_media_params(MediaOp::EditAudio, &json!({"speed": 0.2})).is_err());

        // Audio volume & format checks
        assert!(
            validate_edit_media_params(MediaOp::EditAudio, &json!({"volume_db": 25.0})).is_err()
        );
        assert!(validate_edit_media_params(MediaOp::EditAudio, &json!({"format": "wav"})).is_err());
        let (_, ogg_ext) =
            validate_edit_media_params(MediaOp::EditAudio, &json!({"format": "ogg"})).unwrap();
        assert_eq!(ogg_ext, "ogg");

        // Image crop_box, rotate_deg, flip, layout checks
        assert!(
            validate_edit_media_params(
                MediaOp::EditImage,
                &json!({"crop_box": [0.5, 0.0, 0.4, 1.0]})
            )
            .is_err()
        );
        assert!(
            validate_edit_media_params(MediaOp::EditImage, &json!({"rotate_deg": 45})).is_err()
        );
        assert!(validate_edit_media_params(MediaOp::EditImage, &json!({"flip": "diag"})).is_err());
        assert!(
            validate_edit_media_params(MediaOp::EditImage, &json!({"layout": "spiral"})).is_err()
        );
        let (img, jpg_ext) = validate_edit_media_params(
            MediaOp::EditImage,
            &json!({
                "crop_box": [0.1, 0.2, 0.9, 0.8],
                "rotate_deg": 90,
                "flip": "h",
                "grayscale": true,
                "layout": "grid",
                "format": "jpeg"
            }),
        )
        .unwrap();
        assert_eq!(jpg_ext, "jpg");
        assert_eq!(img["format"], json!("jpg"));
        assert_eq!(img["rotate_deg"], json!(90));

        // Audio DSP preset validation
        for preset in [
            "normalize",
            "voice_clean",
            "bass_boost",
            "reverb",
            "nightcore",
            "slowed_reverb",
        ] {
            let (aud, ext) =
                validate_edit_media_params(MediaOp::EditAudio, &json!({"preset": preset})).unwrap();
            assert_eq!(ext, "mp3");
            assert_eq!(aud["preset"], json!(preset));
        }
        assert!(
            validate_edit_media_params(MediaOp::EditAudio, &json!({"preset": "dubstep"})).is_err()
        );

        // AudioVisualizer validation
        let (vis, vis_ext) = validate_edit_media_params(
            MediaOp::AudioVisualizer,
            &json!({"style": "bars", "theme": "blurple", "title": "Track", "duration": 12.5, "resolution": "720p"}),
        )
        .unwrap();
        assert_eq!(vis_ext, "mp4");
        assert_eq!(vis["style"], json!("bars"));
        assert_eq!(vis["theme"], json!("blurple"));
        assert_eq!(vis["resolution"], json!("1280x720"));
        assert!(
            validate_edit_media_params(MediaOp::AudioVisualizer, &json!({"style": "3d"})).is_err()
        );
        assert!(
            validate_edit_media_params(MediaOp::AudioVisualizer, &json!({"theme": "neon"}))
                .is_err()
        );
        assert!(
            validate_edit_media_params(MediaOp::AudioVisualizer, &json!({"duration": 0.2}))
                .is_err()
        );
        assert!(
            validate_edit_media_params(MediaOp::AudioVisualizer, &json!({"duration": 90.0}))
                .is_err()
        );

        // BurnSubtitles validation
        let (subs, sub_ext) = validate_edit_media_params(
            MediaOp::BurnSubtitles,
            &json!({
                "style": "bold_yellow",
                "cues": [{"start": 0.0, "end": 2.5, "text": "Hello!"}]
            }),
        )
        .unwrap();
        assert_eq!(sub_ext, "mp4");
        assert_eq!(subs["style"], json!("bold_yellow"));
        assert!(validate_edit_media_params(MediaOp::BurnSubtitles, &json!({"cues": []})).is_err());
        assert!(
            validate_edit_media_params(
                MediaOp::BurnSubtitles,
                &json!({"cues": [{"start": 3.0, "end": 2.0, "text": "bad"}]})
            )
            .is_err()
        );
        assert!(
            validate_edit_media_params(
                MediaOp::BurnSubtitles,
                &json!({"cues": [{"start": 0.0, "end": 1.0, "text": "   "}], "style": "clean"})
            )
            .is_err()
        );
    }

    #[test]
    fn default_settings_and_apps_command_are_registered() {
        let settings = Settings::default();
        assert!(settings.python.is_none());
        assert!(settings.use_sandbox);
        assert_eq!(settings.timeout_secs, 90);
        assert_eq!(settings.max_input_bytes, 200 * 1024 * 1024);

        // Chat media/chart tools moved to the general `sandbox` feature; Apps command stays.
        assert!(MediaStudio.tools().is_empty());
        assert_eq!(MediaStudio.commands().len(), 1);
    }

    #[test]
    fn cumulative_input_byte_cap_limits_total_downloads() {
        let mb = 1024 * 1024;
        // First file gets up to per-file cap (200 MB)
        assert_eq!(
            next_input_byte_cap(200 * mb, 0, MAX_TOTAL_INPUT_BYTES).unwrap(),
            200 * mb
        );
        // After 420 MB downloaded, only 80 MB remain under 500 MB total cap
        assert_eq!(
            next_input_byte_cap(200 * mb, 420 * mb, MAX_TOTAL_INPUT_BYTES).unwrap(),
            80 * mb
        );
        // Once 500 MB reached, additional downloads are rejected
        assert!(next_input_byte_cap(200 * mb, 500 * mb, MAX_TOTAL_INPUT_BYTES).is_err());
    }

    #[tokio::test]
    async fn cdn_redirect_policy_blocks_off_domain_and_http_downgrade() {
        use tokio::io::AsyncWriteExt as _;
        use tokio::net::TcpListener;

        for location in [
            "https://example.com/evil.png",
            "http://cdn.discordapp.com/attachments/1/2/downgrade.png",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let loc = location.to_string();
            let server = tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });

            let client = reqwest::Client::builder()
                .redirect(cdn_redirect_policy())
                .no_proxy()
                .build()
                .unwrap();
            let url = format!("http://{addr}/start");
            let err = fetch_with_cap(&client, &url, 1024).await.unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("redirect blocked"),
                "expected redirect blocked for {location}, got: {msg}"
            );
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn fetch_with_cap_enforces_byte_limit() {
        use tokio::io::AsyncWriteExt as _;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let payload = vec![b'x'; 2048];
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&payload).await;
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/big");
        let err = fetch_with_cap(&client, &url, 1024).await.unwrap_err();
        assert!(
            err.to_string().contains("limit"),
            "expected limit error, got: {err:#}"
        );
        let _ = server.await;
    }
}
