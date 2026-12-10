//! Media & File Transformation Studio (`media_studio`): safe video-to-GIF, video/audio/image
//! editing, multi-image collages, and dark-Discord-themed chart rendering.
//!
//! Runs `scripts/media_studio.py` via `crate::util::mujoco::run_script`, so jobs automatically
//! offload to the optional Tailscale GPU worker (`h264_amf`) and fall back seamlessly to local
//! Python on the VPS.

mod apps;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{ReplyFile, ToolDef, ToolReply};
use crate::core::{
    Asker, BotCtx, Command, ComponentInteraction, Feature, ModalInteraction, Result, user_error,
};
use crate::util::discord::{ChannelId, Message, MessageId, Page, get_message, get_messages};
use crate::util::media::{self, ModelImage};
use crate::util::mujoco::{self, MAX_VIDEO_BYTES, Runner};

const TOOL_EDIT_MEDIA: &str = "edit_media";
const TOOL_RENDER_CHART: &str = "render_chart";
const MEDIA_SCRIPT: &str = "scripts/media_studio.py";

/// Default wall-clock timeout for media processing scripts.
pub const DEFAULT_TIMEOUT_SECS: u64 = 90;
/// Default maximum size of a single downloaded Discord attachment (200 MB).
pub const DEFAULT_MAX_INPUT_BYTES: usize = 200 * 1024 * 1024;
/// Cumulative byte cap across all downloaded inputs in one `edit_media` call (500 MB).
pub const MAX_TOTAL_INPUT_BYTES: usize = 500 * 1024 * 1024;
/// Download timeout for Discord CDN attachments.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(90);
/// Maximum input images allowed in a collage.
const MAX_COLLAGE_INPUTS: usize = 6;
/// How many recent messages in the same channel to scan when no explicit source is given.
const CHANNEL_SCAN_LIMIT: u16 = 15;

/// `[features.media_studio]` settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Python executable with `pillow` installed (and optional `mujoco` for GPU helper).
    /// Left out, uses `VIVY_MUJOCO_PYTHON` from the environment or `"python3"`.
    pub python: Option<String>,
    /// Maximum seconds a media job may run before being killed.
    pub timeout_secs: u64,
    /// Maximum bytes allowed per downloaded Discord input attachment.
    pub max_input_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            python: None,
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
}

impl MediaOp {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "video_to_gif" => Some(Self::VideoToGif),
            "edit_video" => Some(Self::EditVideo),
            "edit_audio" => Some(Self::EditAudio),
            "edit_image" => Some(Self::EditImage),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::VideoToGif => "video_to_gif",
            Self::EditVideo => "edit_video",
            Self::EditAudio => "edit_audio",
            Self::EditImage => "edit_image",
        }
    }

    fn max_inputs(self) -> usize {
        match self {
            Self::EditImage => MAX_COLLAGE_INPUTS,
            Self::VideoToGif | Self::EditVideo | Self::EditAudio => 1,
        }
    }

    fn kind_label(self) -> &'static str {
        match self {
            Self::VideoToGif | Self::EditVideo => "video or GIF",
            Self::EditAudio => "audio or video",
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

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && ip.octets()[2] == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            let o = ip.octets();
            let tail = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            if s[..6] == [0; 6] && !(ip.is_unspecified() || ip.is_loopback()) {
                return is_public_ip(IpAddr::V4(tail));
            }
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public_ip(IpAddr::V4(tail));
            }
            if s[0] == 0x2002 {
                return is_public_ip(IpAddr::V4(Ipv4Addr::new(o[2], o[3], o[4], o[5])));
            }
            let first = s[0];
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

struct PublicOnlyDns;

impl Resolve for PublicOnlyDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|address| is_public_ip(address.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} only leads to local or private addresses").into());
            }
            let addrs: Addrs = Box::new(found.into_iter());
            Ok(addrs)
        })
    }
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
    crate::util::http::client_builder()
        .dns_resolver(Arc::new(PublicOnlyDns))
        .redirect(cdn_redirect_policy())
        .no_proxy()
        .build()
        .expect("building Discord CDN download client")
});

async fn fetch_with_cap(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await?
        .error_for_status()?;
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        bail!(
            "the file is {:.1} MB, over the {:.1} MB remaining limit",
            length as f64 / (1024.0 * 1024.0),
            max_bytes as f64 / (1024.0 * 1024.0)
        );
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        data.extend_from_slice(&chunk);
        if data.len() > max_bytes {
            bail!(
                "the file exceeds the {:.1} MB remaining limit",
                max_bytes as f64 / (1024.0 * 1024.0)
            );
        }
    }
    Ok(data)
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
        MediaOp::VideoToGif | MediaOp::EditVideo => "mp4",
        MediaOp::EditAudio => "mp3",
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
        MediaOp::EditAudio => {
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
            MediaOp::VideoToGif | MediaOp::EditVideo | MediaOp::EditAudio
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

/// Resolves input Discord CDN URLs for `edit_media`, strictly enforcing the CDN allowlist
/// and same-channel scoping.
async fn resolve_input_urls(
    ctx: &BotCtx,
    asker: &Asker,
    op: MediaOp,
    args: &Value,
    want_multiple: bool,
) -> Result<Vec<(String, String)>> {
    let max_inputs = op.max_inputs();

    // 1. Explicit `source_urls` (strictly Discord CDN only).
    if let Some(raw_urls) = args.get("source_urls").and_then(Value::as_array) {
        let mut urls = Vec::new();
        for item in raw_urls {
            let Some(raw) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Err(err) = validate_discord_cdn_url(raw) {
                return Err(user_error(format!("Rejected source URL '{raw}': {err}")));
            }
            let ext = extract_ext(raw).unwrap_or_else(|| default_input_ext(op).to_string());
            urls.push((raw.to_string(), ext));
            if urls.len() >= max_inputs {
                break;
            }
        }
        if !urls.is_empty() {
            return Ok(urls);
        }
    }

    // 2. Explicit `message_id` within the SAME channel.
    if let Some(raw_id) = args.get("message_id") {
        let id_u64 = match raw_id {
            Value::String(s) => s.trim().parse::<u64>().ok(),
            Value::Number(n) => n.as_u64(),
            _ => None,
        }
        .filter(|&id| id != 0)
        .ok_or_else(|| user_error("`message_id` must be a valid Discord message ID"))?;

        let msg = get_message(&ctx.http, asker.channel, MessageId::new(id_u64))
            .await
            .map_err(|err| {
                user_error(format!(
                    "Could not read message {id_u64} in this channel: {err:#}"
                ))
            })?;
        let mut found = message_media_urls(&msg, op);
        if found.is_empty()
            && let Some(replied) = &msg.referenced_message
        {
            found.extend(message_media_urls(replied, op));
        }
        found.truncate(max_inputs);
        if found.is_empty() {
            return Err(user_error(format!(
                "Message {id_u64} has no {} attachment.",
                op.kind_label()
            )));
        }
        return Ok(found);
    }

    // 3. Automatic discovery: asker's message -> replied message -> recent messages in same channel.
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(asker_msg) = get_message(&ctx.http, asker.channel, asker.message).await {
        push_unique(
            &mut found,
            &mut seen,
            message_media_urls(&asker_msg, op),
            max_inputs,
        );
        if let Some(replied) = &asker_msg.referenced_message
            && (found.is_empty() || (want_multiple && found.len() < 2))
        {
            push_unique(
                &mut found,
                &mut seen,
                message_media_urls(replied, op),
                max_inputs,
            );
        }
    }

    let need_more = found.is_empty() || (want_multiple && found.len() < 2);
    if need_more
        && let Ok(recent) = get_messages(
            &ctx.http,
            asker.channel,
            Page::Before(asker.message),
            CHANNEL_SCAN_LIMIT,
        )
        .await
    {
        for msg in &recent {
            let items = message_media_urls(msg, op);
            if items.is_empty() {
                continue;
            }
            push_unique(&mut found, &mut seen, items, max_inputs);
            if !want_multiple && !found.is_empty() {
                break;
            }
            if found.len() >= max_inputs {
                break;
            }
        }
    }

    if found.is_empty() {
        return Err(user_error(format!(
            "No {} attachment found in your message, replied message, or recent messages in this channel.",
            op.kind_label()
        )));
    }

    found.truncate(max_inputs);
    Ok(found)
}

fn push_unique(
    found: &mut Vec<(String, String)>,
    seen: &mut HashSet<String>,
    items: Vec<(String, String)>,
    max_inputs: usize,
) {
    for (url, ext) in items {
        if found.len() >= max_inputs {
            break;
        }
        if seen.insert(url.clone()) {
            found.push((url, ext));
        }
    }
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

    if let Some(v) = args.get("duration").and_then(Value::as_f64) {
        if !v.is_finite() || v <= 0.0 {
            return Err("`duration` must be a positive finite number".to_string());
        }
        let max_dur = match op {
            MediaOp::VideoToGif => 15.0,
            MediaOp::EditVideo => 60.0,
            MediaOp::EditAudio => 180.0,
            MediaOp::EditImage => 0.0,
        };
        if max_dur > 0.0 {
            map.insert("duration".into(), json!(v.clamp(0.2, max_dur)));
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

/// Validates and builds the JSON payload for `render_chart`.
fn validate_chart_params(
    args: &Value,
) -> std::result::Result<serde_json::Map<String, Value>, String> {
    let chart_type = args
        .get("chart_type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| "`chart_type` is required ('bar', 'hbar', 'line', or 'pie')".to_string())?;
    if !matches!(chart_type.as_str(), "bar" | "hbar" | "line" | "pie") {
        return Err(format!(
            "unsupported `chart_type` '{chart_type}' (use 'bar', 'hbar', 'line', or 'pie')"
        ));
    }

    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "`title` is required".to_string())?;

    let raw_labels = args
        .get("labels")
        .and_then(Value::as_array)
        .ok_or_else(|| "`labels` must be an array of 1 to 30 strings".to_string())?;
    if raw_labels.is_empty() || raw_labels.len() > 30 {
        return Err("`labels` must contain between 1 and 30 entries".to_string());
    }
    let labels: Vec<String> = raw_labels
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_f64().map(|n| n.to_string()))
                .ok_or_else(|| "each label in `labels` must be a string".to_string())
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let raw_series = args
        .get("series")
        .and_then(Value::as_array)
        .ok_or_else(|| "`series` must be an array of 1 to 5 series objects".to_string())?;
    if raw_series.is_empty() || raw_series.len() > 5 {
        return Err("`series` must contain between 1 and 5 series".to_string());
    }

    let mut clean_series = Vec::with_capacity(raw_series.len());
    for (idx, item) in raw_series.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("series[{idx}] must be an object with `name` and `values`"))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Series {}", idx + 1));
        let vals_arr = obj
            .get("values")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("series[{idx}] is missing `values` array"))?;
        if vals_arr.len() != labels.len() {
            return Err(format!(
                "series[{idx}] ('{name}') has {} values, expected {} to match `labels`",
                vals_arr.len(),
                labels.len()
            ));
        }
        let mut vals = Vec::with_capacity(vals_arr.len());
        for (vi, v) in vals_arr.iter().enumerate() {
            let num = v
                .as_f64()
                .filter(|f| f.is_finite())
                .ok_or_else(|| format!("series[{idx}].values[{vi}] must be a finite number"))?;
            vals.push(num);
        }
        if chart_type == "pie" && idx == 0 {
            if vals.iter().any(|&v| v < 0.0) {
                return Err("pie chart values must be non-negative".to_string());
            }
            if vals.iter().sum::<f64>() <= 0.0 {
                return Err("pie chart values must sum to a positive number".to_string());
            }
        }
        clean_series.push(json!({ "name": name, "values": vals }));
    }

    let mut map = serde_json::Map::new();
    map.insert("op".into(), json!("render_chart"));
    map.insert("chart_type".into(), json!(chart_type));
    map.insert("title".into(), json!(title));
    if let Some(sub) = args.get("subtitle").and_then(Value::as_str).map(str::trim)
        && !sub.is_empty()
    {
        map.insert("subtitle".into(), json!(sub));
    }
    if let Some(yl) = args.get("y_label").and_then(Value::as_str).map(str::trim)
        && !yl.is_empty()
    {
        map.insert("y_label".into(), json!(yl));
    }
    map.insert("labels".into(), json!(labels));
    map.insert("series".into(), Value::Array(clean_series));
    Ok(map)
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

    fn tools(&self) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: TOOL_EDIT_MEDIA,
                description: "Transform a Discord attachment from this channel and attach the result to your reply: \
make a GIF from a video (`video_to_gif`), trim/speed/mute/resize/caption a video (`edit_video`), \
trim/speed/volume/fade audio (`edit_audio`), or crop/rotate/flip/resize/grayscale/caption/collage 1–6 images (`edit_image`). \
Leave `source_urls` and `message_id` out to auto-pick from the asker's message, replied message, or recent channel attachments. \
Only Discord CDN links (`cdn.discordapp.com` / `media.discordapp.net`) are accepted in `source_urls`.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": ["video_to_gif", "edit_video", "edit_audio", "edit_image"],
                            "description": "Transformation to perform."
                        },
                        "message_id": {
                            "type": "string",
                            "description": "Optional message ID in this same channel whose attachment(s) to edit."
                        },
                        "source_urls": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional Discord CDN URLs (cdn.discordapp.com or media.discordapp.net only). Up to 6 for edit_image collages."
                        },
                        "start": { "type": "number", "description": "Start time in seconds (>= 0)." },
                        "duration": { "type": "number", "description": "Clip length in seconds (GIF <= 15, video <= 60, audio <= 180)." },
                        "fps": { "type": "integer", "description": "GIF frame rate (8–24, default 15)." },
                        "width": { "type": "integer", "description": "Output width in px (GIF 200–640, video 128–1280)." },
                        "speed": { "type": "number", "description": "Playback speed (video 0.25–4.0, audio 0.5–3.0)." },
                        "mute": { "type": "boolean", "description": "Drop audio track (edit_video)." },
                        "volume_db": { "type": "number", "description": "Volume change in dB (-24 to +18, edit_audio)." },
                        "fade_in": { "type": "number", "description": "Fade-in seconds (edit_audio)." },
                        "fade_out": { "type": "number", "description": "Fade-out seconds (edit_audio)." },
                        "format": { "type": "string", "description": "Output format: 'mp3'/'ogg' (audio) or 'png'/'jpg' (image)." },
                        "resize": { "type": "integer", "description": "Max image dimension in px (64–2048, edit_image)." },
                        "crop_box": {
                            "type": "array",
                            "items": { "type": "number" },
                            "description": "Normalized crop [x0, y0, x1, y1] in 0..1 (edit_image)."
                        },
                        "rotate_deg": { "type": "integer", "enum": [0, 90, 180, 270], "description": "Clockwise rotation degrees (edit_image)." },
                        "flip": { "type": "string", "enum": ["h", "v"], "description": "Flip horizontally ('h') or vertically ('v') (edit_image)." },
                        "grayscale": { "type": "boolean", "description": "Convert image to grayscale (edit_image)." },
                        "layout": { "type": "string", "enum": ["horizontal", "vertical", "grid"], "description": "Collage layout for 2–6 images (edit_image)." },
                        "padding": { "type": "integer", "description": "Collage padding in px (0–64, edit_image)." },
                        "top_text": { "type": "string", "description": "Optional top meme caption (GIF, video, or image)." },
                        "bottom_text": { "type": "string", "description": "Optional bottom meme caption (GIF, video, or image)." }
                    },
                    "required": ["op"]
                }),
            },
            ToolDef {
                name: TOOL_RENDER_CHART,
                description: "Render a crisp dark-Discord-themed chart PNG (`bar`, `hbar`, `line`, or `pie`) and attach it to your reply. \
Great for stats, leaderboards, comparisons, and trends. Keep your accompanying text brief.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "chart_type": {
                            "type": "string",
                            "enum": ["bar", "hbar", "line", "pie"],
                            "description": "Chart style: vertical bar, horizontal bar, line, or donut pie."
                        },
                        "title": { "type": "string", "description": "Main chart title." },
                        "subtitle": { "type": "string", "description": "Optional subtitle." },
                        "labels": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Category/axis labels (1–30 items)."
                        },
                        "series": {
                            "type": "array",
                            "description": "1–5 data series, each {\"name\": \"...\", \"values\": [...]} matching `labels` length.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "values": {
                                        "type": "array",
                                        "items": { "type": "number" }
                                    }
                                },
                                "required": ["name", "values"]
                            }
                        },
                        "y_label": { "type": "string", "description": "Optional value axis label/unit." }
                    },
                    "required": ["chart_type", "title", "labels", "series"]
                }),
            },
        ]
    }

    fn tool_status(&self, tool: &str, args: &Value) -> Option<&'static str> {
        match tool {
            TOOL_RENDER_CHART => Some("📊 Rendering chart…"),
            TOOL_EDIT_MEDIA => Some(match args.get("op").and_then(Value::as_str) {
                Some("video_to_gif") => "🎞️ Making GIF…",
                Some("edit_video") => "🎬 Editing video…",
                Some("edit_audio") => "🎵 Editing audio…",
                Some("edit_image") => "🖼️ Editing image…",
                _ => "🎬 Processing media…",
            }),
            _ => None,
        }
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        let settings: Settings = ctx.config.feature("media_studio")?;
        let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);

        match name {
            TOOL_RENDER_CHART => run_render_chart(&runner, asker, args).await,
            TOOL_EDIT_MEDIA => run_edit_media(ctx, &settings, &runner, asker, args).await,
            _ => anyhow::bail!("media_studio has no tool named {name}"),
        }
    }
}

async fn run_render_chart(runner: &Runner, asker: &Asker, args: &Value) -> Result<ToolReply> {
    let mut payload_map = validate_chart_params(args).map_err(user_error)?;
    let title = payload_map["title"].as_str().unwrap_or("Chart").to_string();
    let chart_type = payload_map["chart_type"]
        .as_str()
        .unwrap_or("bar")
        .to_string();

    let dir = tempfile::tempdir().context("creating temp dir for chart render")?;
    let out_png = dir.path().join("chart.png");
    payload_map.insert(
        "output_file".into(),
        json!(out_png.to_string_lossy().as_ref()),
    );
    let payload = Value::Object(payload_map);

    let res = match mujoco::run_script(runner, MEDIA_SCRIPT, &payload).await {
        Ok(res) => res,
        Err(err) => {
            warn!(channel = %asker.channel, "render_chart failed: {err:#}");
            return Err(user_error(format!("Chart rendering failed: {err:#}")));
        }
    };

    let png = tokio::fs::read(&out_png)
        .await
        .context("reading rendered chart PNG")?;
    if png.is_empty() {
        return Err(user_error("Rendered chart PNG was empty."));
    }
    if png.len() > MAX_VIDEO_BYTES {
        return Err(user_error("Rendered chart exceeded Discord's 10 MB limit."));
    }

    let w = res.get("width").and_then(Value::as_u64).unwrap_or(1100);
    let h = res.get("height").and_then(Value::as_u64).unwrap_or(680);
    info!(
        channel = %asker.channel,
        chart_type,
        width = w,
        height = h,
        bytes = png.len(),
        "rendered chart"
    );

    Ok(ToolReply {
        text: format!(
            "Rendered the {chart_type} chart \"{title}\" ({w}x{h}) and attached it as chart.png. You can inspect the returned image preview; keep your reply brief."
        ),
        images: vec![ModelImage {
            mime: "image/png",
            data: png.clone(),
        }],
        files: vec![ReplyFile {
            name: "chart.png".to_string(),
            data: png,
            note: format!("[Chart: {title}]"),
        }],
        opened: Vec::new(),
    })
}

/// Processed media output returned by [`execute_edit_media_for_sources`].
struct ProcessedMedia {
    pub out_name: String,
    pub data: Vec<u8>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub preview_png: Option<Vec<u8>>,
}

/// Downloads validated Discord CDN `sources`, invokes `scripts/media_studio.py`, and returns
/// the validated output bytes and optional preview PNG. Shared by the `edit_media` chat tool
/// and right-click `Apps → Media Studio` quick actions.
async fn execute_edit_media_for_sources(
    settings: &Settings,
    runner: &Runner,
    channel: ChannelId,
    op: MediaOp,
    mut payload_map: serde_json::Map<String, Value>,
    out_ext: &'static str,
    sources: &[(String, String)],
) -> Result<ProcessedMedia> {
    let max_input = settings
        .max_input_bytes
        .clamp(1024 * 1024, MAX_TOTAL_INPUT_BYTES);

    let dir = tempfile::tempdir().context("creating temp dir for media_studio")?;
    let mut local_inputs = Vec::with_capacity(sources.len());
    let mut total_downloaded: usize = 0;
    for (idx, (url, ext)) in sources.iter().enumerate() {
        let cap = next_input_byte_cap(max_input, total_downloaded, MAX_TOTAL_INPUT_BYTES)
            .map_err(user_error)?;
        let bytes = download_discord_cdn(url, cap).await.map_err(|err| {
            warn!(%channel, url, "media_studio download failed: {err:#}");
            user_error(format!("Could not download attachment: {err:#}"))
        })?;
        total_downloaded = total_downloaded.saturating_add(bytes.len());
        let dest = dir.path().join(format!("input_{idx}.{ext}"));
        tokio::fs::write(&dest, bytes)
            .await
            .context("writing downloaded attachment to temp file")?;
        local_inputs.push(dest.to_string_lossy().into_owned());
    }

    let out_name = match op {
        MediaOp::VideoToGif => "clip.gif".to_string(),
        MediaOp::EditVideo => "edited.mp4".to_string(),
        MediaOp::EditAudio => format!("edited.{out_ext}"),
        MediaOp::EditImage => {
            if local_inputs.len() >= 2 {
                format!("collage.{out_ext}")
            } else {
                format!("edited.{out_ext}")
            }
        }
    };
    let out_path = dir.path().join(&out_name);
    let preview_path = dir.path().join("preview.png");

    payload_map.insert("input_files".into(), json!(local_inputs));
    payload_map.insert(
        "output_file".into(),
        json!(out_path.to_string_lossy().as_ref()),
    );
    if op != MediaOp::EditAudio {
        payload_map.insert(
            "preview_png".into(),
            json!(preview_path.to_string_lossy().as_ref()),
        );
    }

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
    if data.is_empty() {
        return Err(user_error("Processed media file was empty."));
    }
    if data.len() > MAX_VIDEO_BYTES {
        return Err(user_error(format!(
            "Processed file is too large for Discord ({:.1} MB; cap is 10 MB). Try shorter duration or smaller width.",
            data.len() as f64 / (1024.0 * 1024.0)
        )));
    }

    let preview_png = if op != MediaOp::EditAudio
        && let Ok(bytes) = tokio::fs::read(&preview_path).await
        && !bytes.is_empty()
    {
        Some(bytes)
    } else {
        None
    };

    info!(
        %channel,
        op = op.as_str(),
        inputs = local_inputs.len(),
        out_name,
        bytes = data.len(),
        "processed media"
    );

    Ok(ProcessedMedia {
        out_name,
        data,
        width: res.get("width").and_then(Value::as_u64),
        height: res.get("height").and_then(Value::as_u64),
        preview_png,
    })
}

async fn run_edit_media(
    ctx: &BotCtx,
    settings: &Settings,
    runner: &Runner,
    asker: &Asker,
    args: &Value,
) -> Result<ToolReply> {
    let op_str = args
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| user_error("`op` is required"))?;
    let op = MediaOp::parse(op_str).ok_or_else(|| {
        user_error(format!(
            "unsupported `op` '{op_str}' (use 'video_to_gif', 'edit_video', 'edit_audio', or 'edit_image')"
        ))
    })?;

    let (payload_map, out_ext) = validate_edit_media_params(op, args).map_err(user_error)?;
    let want_multiple = op == MediaOp::EditImage && payload_map.contains_key("layout");

    let sources = resolve_input_urls(ctx, asker, op, args, want_multiple).await?;
    let processed = execute_edit_media_for_sources(
        settings,
        runner,
        asker.channel,
        op,
        payload_map,
        out_ext,
        &sources,
    )
    .await?;

    let mut images = Vec::new();
    if let Some(preview_bytes) = processed.preview_png {
        images.push(ModelImage {
            mime: "image/png",
            data: preview_bytes,
        });
    }

    let size_kb = (processed.data.len() as f64) / 1024.0;
    let dims = match (processed.width, processed.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => format!(", {w}x{h}"),
        _ => String::new(),
    };
    let preview_note = if images.is_empty() {
        ""
    } else {
        " A preview image is attached to this tool result so you can inspect it."
    };

    Ok(ToolReply {
        text: format!(
            "Finished `{}` and attached `{}` ({size_kb:.0} KB{dims}) to your reply.{preview_note} Keep your message brief.",
            op.as_str(),
            processed.out_name,
        ),
        images,
        files: vec![ReplyFile {
            name: processed.out_name.clone(),
            data: processed.data,
            note: format!(
                "[Media Studio {} output: {}]",
                op.as_str(),
                processed.out_name
            ),
        }],
        opened: Vec::new(),
    })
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
    }

    #[test]
    fn chart_param_validation_checks_shape_and_pie_rules() {
        let ok = validate_chart_params(&json!({
            "chart_type": "bar",
            "title": "Messages per Day",
            "labels": ["Mon", "Tue", "Wed"],
            "series": [{"name": "General", "values": [120, 185, 95]}],
            "y_label": "Messages"
        }))
        .unwrap();
        assert_eq!(ok["chart_type"], json!("bar"));

        // Mismatched series length
        assert!(
            validate_chart_params(&json!({
                "chart_type": "line",
                "title": "Bad",
                "labels": ["A", "B"],
                "series": [{"name": "S", "values": [1]}]
            }))
            .is_err()
        );

        // Negative pie slice rejected
        assert!(
            validate_chart_params(&json!({
                "chart_type": "pie",
                "title": "Bad Pie",
                "labels": ["A", "B"],
                "series": [{"name": "S", "values": [-5, 10]}]
            }))
            .is_err()
        );

        // Unknown chart type rejected
        assert!(
            validate_chart_params(&json!({
                "chart_type": "radar",
                "title": "Nope",
                "labels": ["A"],
                "series": [{"name": "S", "values": [1]}]
            }))
            .is_err()
        );
    }

    #[test]
    fn default_settings_and_tools_are_registered() {
        let settings = Settings::default();
        assert!(settings.python.is_none());
        assert_eq!(settings.timeout_secs, 90);
        assert_eq!(settings.max_input_bytes, 200 * 1024 * 1024);

        let tools = MediaStudio.tools();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "edit_media");
        assert_eq!(tools[1].name, "render_chart");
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
