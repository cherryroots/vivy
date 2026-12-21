//! Finding images and videos in a Discord message, downloading them, and turning them into
//! images a model can read.
//!
//! A message carries media in three places: attachments, embeds (link previews, GIF pickers),
//! and plain links in the text. [`find_media`] collects all three without duplicates, and
//! [`load_for_model`] downloads one and returns model-ready images: photos as they are, GIFs
//! and videos as grids of frames (see [`frames`](super::frames)).

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, bail};
use base64::Engine as _;
use futures::stream::{self, StreamExt as _};
use image::AnimationDecoder as _;
use image::imageops::FilterType;
use reqwest::Url;
use twilight_model::channel::message::MessageFlags;

use super::discord::{ChannelId, Http, Message, MessageId, error_code, error_status, get_message};
use tracing::warn;

use super::frames;

/// Photos bigger than this aren't downloaded. Models refuse very large images anyway.
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Largest width or height a decoded picture may have (pixels).
const MAX_IMAGE_SIDE: u32 = 8192;
/// Most memory decoding one picture may allocate (128 MiB).
const MAX_IMAGE_ALLOC: u64 = 128 * 1024 * 1024;
/// GIFs and videos bigger than this aren't downloaded. Discord's own upload limit is 100 MB.
const MAX_VIDEO_BYTES: usize = 100 * 1024 * 1024;
/// Voice messages bigger than this aren't downloaded.
pub const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
/// How long one download may take in all. The download client only limits connecting and
/// silence, so without this a server that trickles bytes could hold up a reply for long.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaKind {
    /// A still image a model reads as it is.
    Image,
    /// An animated GIF, sent to the model as frames.
    Gif,
    Video,
}

/// A piece of media found in a message.
#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    /// Where to download it from.
    pub url: String,
    pub kind: MediaKind,
    /// The file type, like `image/png`.
    pub mime: &'static str,
}

/// The file types the bot understands: extension, MIME type, kind.
const TYPES: &[(&str, &str, MediaKind)] = &[
    ("jpg", "image/jpeg", MediaKind::Image),
    ("jpeg", "image/jpeg", MediaKind::Image),
    ("png", "image/png", MediaKind::Image),
    ("webp", "image/webp", MediaKind::Image),
    // Phone photos and the odd old format. Models don't take these; `load_for_model`
    // converts them to PNG.
    ("heic", "image/heic", MediaKind::Image),
    ("heif", "image/heif", MediaKind::Image),
    ("avif", "image/avif", MediaKind::Image),
    ("bmp", "image/bmp", MediaKind::Image),
    ("tiff", "image/tiff", MediaKind::Image),
    ("tif", "image/tiff", MediaKind::Image),
    ("gif", "image/gif", MediaKind::Gif),
    ("mp4", "video/mp4", MediaKind::Video),
    ("webm", "video/webm", MediaKind::Video),
    ("mov", "video/quicktime", MediaKind::Video),
];

/// Works out what a file is: from the content type Discord reports when there is one,
/// otherwise from the URL's file extension.
fn classify(content_type: Option<&str>, url: &str) -> Option<(MediaKind, &'static str)> {
    if let Some(content_type) = content_type {
        // "image/png; charset=..." -> "image/png"
        let mime = content_type.split(';').next().unwrap_or("").trim();
        return TYPES
            .iter()
            .find(|(_, known, _)| known.eq_ignore_ascii_case(mime))
            .map(|&(_, mime, kind)| (kind, mime));
    }
    let path = Url::parse(url).ok()?.path().to_string();
    let file = path.rsplit('/').next()?;
    let (_, extension) = file.rsplit_once('.')?;
    TYPES
        .iter()
        .find(|(known, _, _)| known.eq_ignore_ascii_case(extension))
        .map(|&(_, mime, kind)| (kind, mime))
}

/// Host and path, without the query string. Discord adds changing query parameters to
/// its CDN links, so this is what identifies a file.
fn dedup_key(url: &str) -> String {
    match Url::parse(url) {
        Ok(url) => format!("{}{}", url.host_str().unwrap_or(""), url.path()),
        Err(_) => url.to_string(),
    }
}

/// Every image, GIF and video in the message, in order: attachments, embeds, then links in
/// the text. Each file appears once.
pub fn find_media(msg: &Message) -> Vec<Media> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    // `key` is the file's original link; `url` is where to download it (Discord's proxy for
    // embeds, which also works when the original site blocks bots).
    // Returns whether the file is media the bot understands (even if it was already added).
    let mut add = |key: &str, url: &str, content_type: Option<&str>| -> bool {
        let Some((kind, mime)) = classify(content_type, key) else {
            return false;
        };
        if seen.insert(dedup_key(key)) {
            found.push(Media {
                url: url.to_string(),
                kind,
                mime,
            });
        }
        true
    };

    for attachment in &msg.attachments {
        add(
            &attachment.url,
            &attachment.url,
            attachment.content_type.as_deref(),
        );
    }

    for embed in &msg.embeds {
        // GIFs from Discord's picker (Klipy, Tenor, Giphy) arrive as a link to the GIF's page
        // plus a "gifv" embed: an MP4 in `video` and a still of it in `thumbnail`. Discord
        // documents gifv as a GIF rendered as a video, so its video is an MP4 even when the
        // link has no file extension.
        let is_gifv = embed.kind == "gifv";
        let mut has_video = false;
        if let Some(video) = &embed.video
            && let Some(original) = &video.url
        {
            let url = video.proxy_url.as_ref().unwrap_or(original);
            has_video = add(original, url, is_gifv.then_some("video/mp4"));
        }
        if let Some(image) = &embed.image {
            add(
                &image.url,
                image.proxy_url.as_ref().unwrap_or(&image.url),
                None,
            );
        }
        // A thumbnail next to a video is a still of that video, so it adds nothing. Alone it's
        // a link preview image (a YouTube thumbnail, an article picture), which is worth seeing.
        if let Some(thumbnail) = &embed.thumbnail
            && !has_video
        {
            let url = thumbnail.proxy_url.as_ref().unwrap_or(&thumbnail.url);
            add(&thumbnail.url, url, None);
        }
    }

    for link in links(&msg.content) {
        add(link, link, None);
    }
    found
}

/// An attached file that isn't a picture or video: a PDF, a spreadsheet, a text file...
#[derive(Debug, Clone, PartialEq)]
pub struct FoundFile {
    pub url: String,
    pub name: String,
    /// Like `application/pdf`; `application/octet-stream` when Discord doesn't say.
    pub mime: String,
}

/// Whether `msg` is a Discord voice message (`IS_VOICE_MESSAGE`, bit 13).
pub fn is_voice_message(msg: &Message) -> bool {
    msg.flags
        .is_some_and(|flags| flags.contains(MessageFlags::IS_VOICE_MESSAGE))
}

/// The audio attachment of a Discord voice message, if `msg` is one.
pub fn find_voice_message(msg: &Message) -> Option<FoundFile> {
    if !is_voice_message(msg) {
        return None;
    }
    let attachment = msg.attachments.iter().find(|a| {
        a.content_type
            .as_deref()
            .and_then(|t| t.split(';').next())
            .is_some_and(|t| t.trim().starts_with("audio/"))
            || a.filename.to_ascii_lowercase().ends_with(".ogg")
    })?;
    let mime = attachment
        .content_type
        .as_deref()
        .and_then(|t| t.split(';').next())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "audio/ogg".to_string());
    Some(FoundFile {
        url: attachment.url.clone(),
        name: attachment.filename.clone(),
        mime,
    })
}

/// The message's attachments that [`find_media`] doesn't take, in order. Voice messages are
/// handled separately by [`find_voice_message`].
pub fn find_files(msg: &Message) -> Vec<FoundFile> {
    if is_voice_message(msg) {
        return Vec::new();
    }
    msg.attachments
        .iter()
        .filter(|a| classify(a.content_type.as_deref(), &a.url).is_none())
        .map(|a| FoundFile {
            url: a.url.clone(),
            name: a.filename.clone(),
            mime: a
                .content_type
                .as_deref()
                .and_then(|t| t.split(';').next())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "application/octet-stream".to_string()),
        })
        .collect()
}

/// The http(s) links in a message's text, including `<link>` (no preview) and links in
/// brackets.
pub fn links(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .filter_map(|word| {
            let start = word.find("https://").or_else(|| word.find("http://"))?;
            let link = &word[start..];
            let link = link.split('>').next().unwrap_or(link);
            // Also markdown around the link: ||spoiler||, **bold**, `code`...
            Some(link.trim_end_matches([
                ')', ']', '.', ',', '!', '?', '"', '\'', '|', '*', '_', '~', '`',
            ]))
        })
        .collect()
}

/// Returns `true` for URLs that Discord never unfurls into link-preview embeds (Discord
/// channel/message jump links and obvious non-HTML raw file or API endpoints), so
/// [`with_previews`] avoids the 2-second REST re-fetch sleep on them.
fn never_unfurls(link: &str) -> bool {
    let Ok(url) = Url::parse(link) else {
        return false;
    };
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let path = url.path();
    if matches!(
        host.as_str(),
        "discord.com"
            | "ptb.discord.com"
            | "canary.discord.com"
            | "discordapp.com"
            | "www.discord.com"
            | "www.discordapp.com"
    ) && (path == "/channels" || path.starts_with("/channels/"))
    {
        return true;
    }
    if host.starts_with("api.")
        || matches!(
            host.as_str(),
            "raw.githubusercontent.com" | "gist.githubusercontent.com"
        )
    {
        return true;
    }
    let lower_path = path.to_ascii_lowercase();
    if let Some(rest) = lower_path.strip_prefix("/api/v")
        && rest
            .split('/')
            .next()
            .is_some_and(|ver| !ver.is_empty() && ver.chars().all(|c| c.is_ascii_digit()))
    {
        return true;
    }
    if let Some(file) = lower_path.rsplit('/').next()
        && let Some((_, ext)) = file.rsplit_once('.')
        && matches!(
            ext,
            "json"
                | "jsonl"
                | "ndjson"
                | "csv"
                | "tsv"
                | "txt"
                | "log"
                | "xml"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "conf"
                | "zip"
                | "tar"
                | "gz"
                | "tgz"
                | "bz2"
                | "xz"
                | "7z"
                | "rar"
                | "zst"
                | "pdf"
                | "bin"
                | "exe"
                | "dmg"
                | "iso"
                | "deb"
                | "rpm"
                | "apk"
                | "wasm"
                | "so"
                | "dll"
                | "dylib"
                | "parquet"
                | "sqlite"
                | "db"
                | "sql"
                | "rss"
                | "atom"
        )
    {
        return true;
    }
    false
}

/// The links in a message's text that Discord may give a preview, each once: not the ones
/// written as `<link>`, not Discord jump links or raw/API links that never unfurl, and none
/// when the message's previews are turned off.
pub fn preview_links(msg: &Message) -> Vec<&str> {
    if msg
        .flags
        .is_some_and(|f| f.contains(MessageFlags::SUPPRESS_EMBEDS))
    {
        return Vec::new();
    }
    let mut found: Vec<&str> = Vec::new();
    for word in msg.content.split_whitespace() {
        for link in links(word) {
            let wrapped = word.contains(&format!("<{link}"));
            if !wrapped && !never_unfurls(link) && !found.contains(&link) {
                found.push(link);
            }
        }
    }
    found
}

/// Discord sometimes adds link previews (and the GIF of a GIF link) a moment after the
/// message arrives. When a message has links that can get a preview but no previews yet,
/// wait and read it again. Links written as `<link>` never get one, so they aren't waited for.
pub async fn with_previews(http: &Http, msg: &Message) -> Message {
    if preview_links(msg).is_empty() || !msg.embeds.is_empty() {
        return msg.clone();
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    match get_message(http, msg.channel_id, msg.id).await {
        // Messages read back through the REST API carry no server id or member, so keep
        // the gateway's. Without the server id, chat took the message for a DM.
        Ok(mut fresh) => {
            fresh.guild_id = fresh.guild_id.or(msg.guild_id);
            if fresh.member.is_none() {
                fresh.member = msg.member.clone();
            }
            if let Some(referenced) = fresh.referenced_message.as_deref_mut() {
                referenced.guild_id = referenced.guild_id.or(fresh.guild_id);
            }
            fresh
        }
        Err(err) => {
            warn!("couldn't read the message again for link previews: {err:#}");
            msg.clone()
        }
    }
}

// ---- Safe downloads ----
//
// Links in messages are written by anyone, so a download must not reach the bot's own
// machine or home network (like http://127.0.0.1:8080/admin or the router at 192.168.1.1).
// Three checks, because each closes a different gap:
// - the link itself must not name a local host or a private address (`check_url`);
// - a name is looked up first, and private addresses it points to are dropped
//   (`PublicOnly`), so a public-looking name can't lead home either;
// - every redirect is checked like the first link (the client's redirect policy).

/// The client every download uses, with the checks above. It skips the system proxy: through
/// a proxy, the bot can't see which address a name really leads to.
static SAFE_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    super::http::safe_client_builder(reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if let Err(err) = check_url(attempt.url().as_str()) {
            attempt.error(err)
        } else {
            attempt.follow()
        }
    }))
    .build()
    .expect("building the download client")
});

/// The HTTP client for fetching links from messages: refuses local and private addresses,
/// at every redirect too.
pub fn safe_client() -> &'static reqwest::Client {
    &SAFE_CLIENT
}

/// Refuses links that aren't http(s), contain credentials, or name a local host or private
/// address. Names are checked again when looked up (see [`super::http::PublicOnlyDns`]).
pub fn check_url(url: &str) -> Result<(), String> {
    super::http::check_public_url(url).map(|_| ())
}

/// Downloads `url`, giving up once it is bigger than `max_bytes`. Local and private
/// addresses are refused (see [`safe_client`]).
pub async fn download(url: &str, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    check_url(url).map_err(anyhow::Error::msg)?;
    fetch(safe_client(), url, max_bytes).await
}

/// The download itself, without the address checks (tests serve files from 127.0.0.1).
async fn fetch(client: &reqwest::Client, url: &str, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let response = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await?
        .error_for_status()?;
    super::http::read_bounded(response, max_bytes).await
}

/// Downloads a video as it is, for a model that watches videos itself.
pub async fn download_video(url: &str) -> anyhow::Result<Vec<u8>> {
    download(url, MAX_VIDEO_BYTES).await
}

/// Downloads a Discord voice message's audio, capped at [`MAX_AUDIO_BYTES`].
pub async fn download_audio(url: &str) -> anyhow::Result<Vec<u8>> {
    download(url, MAX_AUDIO_BYTES).await
}

/// The YouTube video `link` points at, as a plain watch link
/// (`https://www.youtube.com/watch?v=<id>`): from `youtube.com/watch?v=`, `youtu.be/`,
/// `/shorts/`, `/live/` and `/embed/` links. A link that starts partway (`t=1m30s`, or
/// `start=` on embeds) keeps that as `&t=<seconds>` (see [`youtube_start`]). `None` for
/// anything else.
pub fn youtube_link(link: &str) -> Option<String> {
    let url = Url::parse(link).ok()?;
    let host = url.host_str()?.trim_start_matches("www.");
    let mut path = url.path_segments()?;
    let id = match host {
        "youtu.be" => path.next()?.to_string(),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" => match path.next()? {
            "watch" => url
                .query_pairs()
                .find(|(key, _)| key == "v")
                .map(|(_, value)| value.to_string())?,
            "shorts" | "live" | "embed" => path.next()?.to_string(),
            _ => return None,
        },
        _ => return None,
    };
    // Video IDs are 11 letters, digits, '-' and '_'.
    let valid = id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        return None;
    }
    // The start time, from the query (`t=`, `start=`) or a `#t=` at the end.
    let start = url
        .query_pairs()
        .find(|(key, _)| key == "t" || key == "start")
        .map(|(_, value)| value.to_string())
        .or_else(|| url.fragment()?.strip_prefix("t=").map(str::to_string))
        .and_then(|value| seconds(&value))
        .filter(|&start| start > 0);
    Some(match start {
        Some(start) => format!("https://www.youtube.com/watch?v={id}&t={start}"),
        None => format!("https://www.youtube.com/watch?v={id}"),
    })
}

/// Where a watch link from [`youtube_link`] starts, in seconds, and the link without it.
pub fn youtube_start(link: &str) -> Option<(&str, u64)> {
    let (plain, start) = link.split_once("&t=")?;
    Some((plain, start.parse().ok()?))
}

/// A YouTube time in seconds: `90`, `90s`, `1m30s` or `1h2m3s`.
fn seconds(value: &str) -> Option<u64> {
    if let Ok(plain) = value.parse() {
        return Some(plain);
    }
    let mut total: u64 = 0;
    let mut number = String::new();
    for c in value.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit: u64 = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        let amount = number.parse::<u64>().ok()?;
        let part = amount.checked_mul(unit)?;
        total = total.checked_add(part)?;
        number.clear();
    }
    number.is_empty().then_some(total)
}

/// Payloads above this size offload base64 encoding onto `tokio::task::spawn_blocking`
/// in [`ModelImage::data_url_async`].
const ASYNC_BASE64_THRESHOLD: usize = 64 * 1024;

fn encode_data_url(mime: &str, data: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    format!("data:{mime};base64,{encoded}")
}

/// An image ready to send to a model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelImage {
    pub mime: &'static str,
    pub data: Arc<Vec<u8>>,
}

impl ModelImage {
    pub fn new(mime: &'static str, data: impl Into<Arc<Vec<u8>>>) -> Self {
        Self {
            mime,
            data: data.into(),
        }
    }

    /// The image as a `data:` URL, the form OpenAI accepts inline.
    pub fn data_url(&self) -> String {
        encode_data_url(self.mime, &self.data)
    }

    /// Async version of [`ModelImage::data_url`] that offloads base64 encoding onto
    /// `tokio::task::spawn_blocking` when the image payload exceeds 64 KiB.
    pub async fn data_url_async(&self) -> String {
        if self.data.len() <= ASYNC_BASE64_THRESHOLD {
            return self.data_url();
        }
        let mime = self.mime;
        let data = Arc::clone(&self.data);
        tokio::task::spawn_blocking(move || encode_data_url(mime, &data))
            .await
            .unwrap_or_else(|_| self.data_url())
    }

    /// A file name for the image, for putting it in a code sandbox: like
    /// `image-1a2b3c4d.png`, named by its bytes (FNV-1a), so two images don't get the same
    /// name (Discord calls every pasted screenshot image.png) and one image always gets the
    /// same name.
    pub fn file_name(&self) -> String {
        let mut hash: u32 = 0x811c_9dc5;
        for &byte in self.data.as_slice() {
            hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
        let extension = self.mime.rsplit('/').next().unwrap_or("png");
        format!("image-{hash:08x}.{extension}")
    }
}

/// Largest width or height allowed for tool-result images sent to models.
pub const MAX_TOOL_IMAGE_SIDE: u32 = 1568;
/// Maximum raw byte size for tool-result images (~4.67 MiB base64 < Claude's 5 MB cap).
pub const MAX_TOOL_IMAGE_BYTES: usize = 3_500_000;

fn is_model_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

/// Normalizes and downscales an image so it fits within [`MAX_TOOL_IMAGE_SIDE`] (1568 px) and
/// [`MAX_TOOL_IMAGE_BYTES`] (3.5 MiB), converting oversized PNGs to JPEG if needed.
pub async fn prepare_for_model(image: ModelImage) -> anyhow::Result<ModelImage> {
    if is_model_image_mime(image.mime)
        && image.data.len() <= MAX_TOOL_IMAGE_BYTES
        && let Ok(reader) =
            image::ImageReader::new(std::io::Cursor::new(&*image.data)).with_guessed_format()
        && let Ok((width, height)) = reader.into_dimensions()
        && width > 0
        && height > 0
        && width <= MAX_TOOL_IMAGE_SIDE
        && height <= MAX_TOOL_IMAGE_SIDE
    {
        return Ok(image);
    }

    tokio::task::spawn_blocking(move || prepare_for_model_blocking(image)).await?
}

fn prepare_for_model_blocking(image: ModelImage) -> anyhow::Result<ModelImage> {
    let picture = decode_bounded(&image.data).context("decoding the picture")?;
    let within_bounds =
        picture.width() <= MAX_TOOL_IMAGE_SIDE && picture.height() <= MAX_TOOL_IMAGE_SIDE;
    if is_model_image_mime(image.mime) && image.data.len() <= MAX_TOOL_IMAGE_BYTES && within_bounds
    {
        return Ok(image);
    }

    let mut current = if within_bounds {
        picture
    } else {
        picture.thumbnail(MAX_TOOL_IMAGE_SIDE, MAX_TOOL_IMAGE_SIDE)
    };

    if !matches!(image.mime, "image/jpeg" | "image/webp") {
        let mut png = Vec::new();
        current
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .context("encoding the PNG")?;
        if png.len() <= MAX_TOOL_IMAGE_BYTES {
            return Ok(ModelImage::new("image/png", png));
        }
    }

    for _ in 0..8 {
        for quality in [88u8, 75, 60] {
            let jpg = encode_jpeg(&current, quality)?;
            if jpg.len() <= MAX_TOOL_IMAGE_BYTES {
                return Ok(ModelImage::new("image/jpeg", jpg));
            }
        }
        let max_dim = current.width().max(current.height());
        if max_dim <= 256 {
            break;
        }
        let next_side = ((max_dim * 3) / 4).max(256);
        current = current.thumbnail(next_side, next_side);
    }

    bail!(
        "image could not be compressed under {} bytes",
        MAX_TOOL_IMAGE_BYTES
    )
}

fn encode_jpeg(picture: &image::DynamicImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut jpg = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, quality);
    picture
        .to_rgb8()
        .write_with_encoder(encoder)
        .context("encoding the JPEG")?;
    Ok(jpg)
}

/// Returns `true` if `data` appears to be an image exceeding `max_bytes` or `max_side` on
/// either dimension. Invalid/unreadable headers within `max_bytes` return `false` so callers
/// avoid spawning blocking decode work on non-images.
fn exceeds_image_bounds(data: &[u8], max_side: u32, max_bytes: usize) -> bool {
    if data.len() > max_bytes {
        return true;
    }
    image_dimensions(data).is_some_and(|(width, height)| width > max_side || height > max_side)
}

fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
}

fn is_animated_gif(data: &[u8]) -> bool {
    let Ok(decoder) = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(data)) else {
        return false;
    };
    decoder.into_frames().take(2).count() > 1
}

/// Returns a downscaled/re-encoded JPEG copy of `data` that fits within `max_side` pixels per
/// side and `max_bytes` bytes, or `None` when the image already fits, is non-resizable (e.g.
/// an animated GIF), or cannot be decoded/fit within bounds.
///
/// Runs image decoding, resizing, and JPEG encoding off-thread via `tokio::task::spawn_blocking`.
pub async fn shrink_image(
    data: Arc<Vec<u8>>,
    mime: &'static str,
    max_side: u32,
    max_bytes: usize,
) -> Option<ModelImage> {
    if max_side == 0 || max_bytes == 0 {
        return None;
    }
    if !exceeds_image_bounds(&data, max_side, max_bytes) {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        if (mime == "image/gif" || image::guess_format(&data).ok() == Some(image::ImageFormat::Gif))
            && is_animated_gif(&data)
        {
            return None;
        }
        let image = decode_bounded(&data).ok()?;
        let fits = image.width() <= max_side && image.height() <= max_side;
        if fits && data.len() <= max_bytes {
            return None;
        }
        // `resize` shrinks to fit within `(max_side, max_side)` preserving aspect ratio; when
        // only bytes exceed `max_bytes`, keep the original dimensions first.
        let mut current = if fits {
            image
        } else {
            image.resize(max_side, max_side, FilterType::Lanczos3)
        };
        for _ in 0..6 {
            for quality in [75u8, 60] {
                if let Ok(jpg) = encode_jpeg(&current, quality)
                    && jpg.len() <= max_bytes
                {
                    return Some(ModelImage::new("image/jpeg", jpg));
                }
            }
            let max_dim = current.width().max(current.height());
            if max_dim <= 128 {
                break;
            }
            let next_side = ((max_dim * 3) / 4).max(128);
            current = current.resize(next_side, next_side, FilterType::Lanczos3);
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// A Discord profile picture link (`.webp`, or `.gif` when animated) as a still PNG of
/// `size` pixels, which every model reads; an animated one gives its first frame.
pub fn png_link(url: &str, size: u32) -> String {
    let base = url.split('?').next().unwrap_or(url);
    let (folder, file) = base.rsplit_once('/').unwrap_or(("", base));
    let stem = file.split('.').next().unwrap_or(file);
    format!("{folder}/{stem}.png?size={size}")
}

/// Image decoding limits shared everywhere: refuses huge dimensions or decompression bombs
/// so a small file can't ask for gigabytes of memory.
fn image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC);
    limits
}

/// Decodes a picture from bytes, guessing its format and enforcing [`image_limits`] so a
/// small file can't ask for gigabytes of memory.
pub fn decode_bounded(data: &[u8]) -> image::ImageResult<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    reader.limits(image_limits());
    reader.decode()
}

/// Whether `data` starts with an ISO BMFF `ftyp` box for HEIC, HEIF or AVIF.
/// `image::guess_format` doesn't know HEIC/HEIF, so we check the container brand.
fn is_heif_or_avif(data: &[u8]) -> bool {
    let Some(header) = data.get(..12) else {
        return false;
    };
    &header[4..8] == b"ftyp"
        && matches!(
            &header[8..12],
            b"heic"
                | b"heix"
                | b"hevc"
                | b"hevx"
                | b"heim"
                | b"heis"
                | b"hevm"
                | b"hevs"
                | b"mif1"
                | b"msf1"
                | b"avif"
                | b"avis"
        )
}

/// Checks that `data` is actually a picture (from its magic bytes, not the URL or header)
/// and returns it in a format models accept: PNG, JPEG and WebP stay as they are, a GIF
/// gives its first frame as PNG, and HEIC/HEIF/AVIF/BMP/TIFF are converted to PNG via
/// ffmpeg. Refuses HTML, text or other non-image bytes.
pub async fn decode_or_convert_image(data: Vec<u8>) -> anyhow::Result<ModelImage> {
    match image::guess_format(&data) {
        Ok(image::ImageFormat::Png) => Ok(ModelImage::new("image/png", data)),
        Ok(image::ImageFormat::Jpeg) => Ok(ModelImage::new("image/jpeg", data)),
        Ok(image::ImageFormat::WebP) => Ok(ModelImage::new("image/webp", data)),
        Ok(image::ImageFormat::Gif) => {
            let png = first_frame_png(data).await?;
            Ok(ModelImage::new("image/png", png))
        }
        Ok(_) => {
            let png = frames::to_png(&data).await?;
            Ok(ModelImage::new("image/png", png))
        }
        Err(_) if is_heif_or_avif(&data) => {
            let png = frames::to_png(&data).await?;
            Ok(ModelImage::new("image/png", png))
        }
        Err(_) => bail!("it isn't a picture (a web page? Use the picture's own link)"),
    }
}

/// Downloads `media` and returns the images a model should see: the image itself, or frame
/// grids for a GIF or video.
pub async fn load_for_model(media: &Media) -> anyhow::Result<Vec<ModelImage>> {
    load_for_model_with_layout(media, None).await
}

/// Downloads `media` and converts it for a model, using `layout` for GIFs/videos when
/// supplied (otherwise [`frames::Layout::for_kind`]).
pub async fn load_for_model_with_layout(
    media: &Media,
    layout: Option<frames::Layout>,
) -> anyhow::Result<Vec<ModelImage>> {
    let max_bytes = match media.kind {
        MediaKind::Image => MAX_IMAGE_BYTES,
        MediaKind::Gif | MediaKind::Video => MAX_VIDEO_BYTES,
    };
    let data = download(&media.url, max_bytes)
        .await
        .with_context(|| format!("downloading {}", media.url))?;
    load_for_model_bytes(media, data, layout).await
}

async fn load_for_model_bytes(
    media: &Media,
    data: Vec<u8>,
    layout: Option<frames::Layout>,
) -> anyhow::Result<Vec<ModelImage>> {
    if media.kind == MediaKind::Image {
        let image = decode_or_convert_image(data)
            .await
            .with_context(|| format!("reading {}", media.url))?;
        return Ok(vec![image]);
    }
    let layout = layout.unwrap_or_else(|| frames::Layout::for_kind(media.kind));
    let grids = match frames::frame_grids(&data, layout).await {
        Ok(grids) => grids,
        // A GIF ffmpeg can't read may still decode as a picture: send its first frame, so
        // the model sees something instead of nothing.
        Err(error) if media.kind == MediaKind::Gif => {
            let png = first_frame_png(data)
                .await
                .with_context(|| format!("reading frames from {}: {error:#}", media.url))?;
            warn!(url = %media.url, "couldn't read the GIF's frames ({error:#}), sending its first frame");
            vec![png]
        }
        Err(error) => {
            return Err(error.context(format!("reading frames from {}", media.url)));
        }
    };
    Ok(grids
        .into_iter()
        .map(|data| ModelImage::new("image/png", data))
        .collect())
}

fn small_layout(kind: MediaKind, max_side: u32, max_images: usize) -> Option<frames::Layout> {
    match kind {
        MediaKind::Image => None,
        MediaKind::Gif | MediaKind::Video => {
            Some(frames::Layout::for_kind_bounded(kind, max_images, max_side))
        }
    }
}

/// [`load_for_model`] made cheaper, for pictures nobody asked her to look at closely: at
/// most `max_images` images (a long GIF or video keeps its first frame grids), each shrunk
/// to fit in `max_side` × `max_side` pixels. Models bill a picture by its size, so a 512 px
/// one costs about a sixth of a full-size screenshot.
pub async fn load_small(
    media: &Media,
    max_side: u32,
    max_images: usize,
) -> anyhow::Result<Vec<ModelImage>> {
    if max_images == 0 {
        return Ok(Vec::new());
    }
    let layout = small_layout(media.kind, max_side, max_images);
    let images = load_for_model_with_layout(media, layout).await?;
    finalize_small_images(images, max_side, max_images).await
}

#[cfg(test)]
async fn load_small_from_bytes(
    media: &Media,
    data: Vec<u8>,
    max_side: u32,
    max_images: usize,
) -> anyhow::Result<Vec<ModelImage>> {
    if max_images == 0 {
        return Ok(Vec::new());
    }
    let layout = small_layout(media.kind, max_side, max_images);
    let images = load_for_model_bytes(media, data, layout).await?;
    finalize_small_images(images, max_side, max_images).await
}

async fn finalize_small_images(
    mut images: Vec<ModelImage>,
    max_side: u32,
    max_images: usize,
) -> anyhow::Result<Vec<ModelImage>> {
    images.truncate(max_images);
    let mut small = Vec::with_capacity(images.len());
    for image in images {
        // Bounded ffmpeg frame grids already fit `max_side` × `max_side`, so a quick header
        // check skips the redundant Rust decode -> thumbnail -> PNG-reencode pass.
        if let Some((width, height)) = image_dimensions(&image.data)
            && width <= max_side
            && height <= max_side
        {
            small.push(image);
        } else {
            small.push(shrink(image, max_side).await?);
        }
    }
    Ok(small)
}

/// A still picture from a link someone gave (not one found in a message): downloaded like
/// the rest (local and private addresses refused, at most 20 MB), its type read from its
/// bytes, since a link may not say. JPEG, PNG and WebP come as they are; a GIF gives its
/// first frame and other picture types (including HEIC/HEIF/AVIF) are converted to PNG.
pub async fn load_still(url: &str) -> anyhow::Result<ModelImage> {
    let data = download(url, MAX_IMAGE_BYTES).await?;
    decode_or_convert_image(data).await
}

/// `image` shrunk to fit in `max_side` × `max_side` pixels, as a PNG. One that already fits
/// is left as it is.
async fn shrink(image: ModelImage, max_side: u32) -> anyhow::Result<ModelImage> {
    tokio::task::spawn_blocking(move || {
        let picture = decode_bounded(&image.data).context("decoding the picture")?;
        if picture.width() <= max_side && picture.height() <= max_side {
            return Ok(image);
        }
        // Keeps the shape: the longer side becomes `max_side`.
        let smaller = picture.thumbnail(max_side, max_side);
        let mut png = Vec::new();
        smaller
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .context("encoding the PNG")?;
        Ok(ModelImage::new("image/png", png))
    })
    .await?
}

/// The first frame of a GIF as a PNG, decoded without ffmpeg.
async fn first_frame_png(data: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let mut reader =
            image::ImageReader::with_format(std::io::Cursor::new(&data), image::ImageFormat::Gif);
        reader.limits(image_limits());
        let picture = reader.decode().context("decoding the GIF")?;
        let mut png = Vec::new();
        picture
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .context("encoding the PNG")?;
        Ok(png)
    })
    .await?
}

/// Returns the image MIME type for a file path when it is a model-inspectable image format
/// (PNG, JPEG, WebP, or GIF).
pub fn image_mime_for(path: &str) -> Option<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// A downloaded Discord attachment ready to be streamed into a sandbox or worker job.
#[derive(Debug, Clone)]
pub struct StagedAttachment {
    pub name: String,
    pub data: Vec<u8>,
}

/// Result of staging Discord attachments: downloaded files plus structured warning notes for
/// skipped/unavailable messages or failed downloads (rather than silently dropping them or
/// aborting the whole run on synthetic routine message IDs).
#[derive(Debug, Clone, Default)]
pub struct StagedAttachments {
    pub files: Vec<StagedAttachment>,
    pub warnings: Vec<String>,
}

/// Byte and file-count caps enforced while staging Discord attachments.
#[derive(Debug, Clone, Copy)]
pub struct StageAttachmentLimits {
    pub max_files: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
}

/// Downloads attachments from the triggering message (plus its replied-to message when
/// `include_current` is true) and any explicit `explicit_ids` in `channel`.
///
/// Missing/synthetic messages (e.g. Discord 404 / error code `10008` during scheduled routine
/// runs) and individual download failures are recorded in [`StagedAttachments::warnings`] instead
/// of aborting the whole tool call. Invalid explicit message IDs still return an error.
pub async fn stage_discord_attachments(
    http: &Http,
    channel: ChannelId,
    current_message: MessageId,
    include_current: bool,
    explicit_ids: &[String],
    limits: StageAttachmentLimits,
) -> anyhow::Result<StagedAttachments> {
    stage_discord_attachments_with(
        current_message,
        include_current,
        explicit_ids,
        limits,
        |mid| async move { get_message(http, channel, mid).await },
        |url, cap| async move { download(&url, cap).await },
    )
    .await
}

async fn stage_discord_attachments_with<FM, FMRet, FD, FDRet>(
    current_message: MessageId,
    include_current: bool,
    explicit_ids: &[String],
    limits: StageAttachmentLimits,
    mut fetch_msg: FM,
    mut fetch_bytes: FD,
) -> anyhow::Result<StagedAttachments>
where
    FM: FnMut(MessageId) -> FMRet,
    FMRet: Future<Output = anyhow::Result<Message>>,
    FD: FnMut(String, usize) -> FDRet,
    FDRet: Future<Output = anyhow::Result<Vec<u8>>>,
{
    let mut target_ids: Vec<(MessageId, bool)> = Vec::new();
    let mut seen_ids = HashSet::new();

    if include_current && seen_ids.insert(current_message) {
        target_ids.push((current_message, true));
    }
    for raw in explicit_ids {
        let trimmed = raw.trim();
        let parsed: u64 = trimmed
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid message ID '{raw}'"))?;
        let mid = MessageId::new_checked(parsed)
            .ok_or_else(|| anyhow::anyhow!("invalid message ID '{raw}'"))?;
        if seen_ids.insert(mid) {
            target_ids.push((mid, false));
        }
    }

    let mut urls: Vec<(String, String)> = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut warnings = Vec::new();
    let mut capped_count = 0usize;

    let mut collect_msg = |msg: &Message| {
        for att in &msg.attachments {
            if !seen_urls.insert(att.url.clone()) {
                continue;
            }
            if urls.len() >= limits.max_files {
                capped_count += 1;
                continue;
            }
            urls.push((att.filename.clone(), att.url.clone()));
        }
    };

    let msg_futs: Vec<_> = target_ids
        .iter()
        .enumerate()
        .map(|(idx, &(mid, _))| {
            let fut = fetch_msg(mid);
            async move { (idx, fut.await) }
        })
        .collect();
    let mut msg_results: Vec<Option<anyhow::Result<Message>>> = std::iter::repeat_with(|| None)
        .take(target_ids.len())
        .collect();
    let mut msg_stream = stream::iter(msg_futs).buffer_unordered(4);
    while let Some((idx, res)) = msg_stream.next().await {
        msg_results[idx] = Some(res);
    }

    for ((mid, is_current), slot) in target_ids.into_iter().zip(msg_results) {
        match slot.expect("all message slots populated") {
            Ok(msg) => {
                collect_msg(&msg);
                if is_current && let Some(ref_msg) = msg.referenced_message.as_deref() {
                    collect_msg(ref_msg);
                }
            }
            Err(err) => {
                let is_not_found =
                    error_code(&err) == Some(10008) || error_status(&err) == Some(404);
                if is_current && is_not_found {
                    warnings.push(format!(
                        "No triggering Discord message found for ID {mid} (e.g. scheduled routine or deleted message); skipped `include_attachments`."
                    ));
                } else if is_not_found {
                    warnings.push(format!(
                        "Could not fetch message {mid} for attachments: message not found (404)."
                    ));
                } else {
                    warn!(message_id = %mid, "failed fetching message for attachment staging: {err:#}");
                    warnings.push(format!(
                        "Could not fetch message {mid} for attachments: {err:#}"
                    ));
                }
            }
        }
    }

    if capped_count > 0 {
        warnings.push(format!(
            "Skipped {capped_count} additional attachment(s) beyond the {} file staging limit.",
            limits.max_files
        ));
    }

    if limits.max_total_bytes == 0 {
        for (raw_name, _) in urls {
            warnings.push(format!(
                "Skipped attachment '{raw_name}': total staging budget (0 bytes) reached."
            ));
        }
        return Ok(StagedAttachments {
            files: Vec::new(),
            warnings,
        });
    }

    let per_file_cap = limits.max_file_bytes.min(limits.max_total_bytes);
    let download_futs: Vec<_> = urls
        .iter()
        .enumerate()
        .map(|(idx, (_, url))| {
            let fut = fetch_bytes(url.clone(), per_file_cap);
            async move { (idx, fut.await) }
        })
        .collect();
    let mut downloaded: Vec<Option<anyhow::Result<Vec<u8>>>> =
        std::iter::repeat_with(|| None).take(urls.len()).collect();
    let mut dl_stream = stream::iter(download_futs).buffer_unordered(4);
    while let Some((idx, res)) = dl_stream.next().await {
        downloaded[idx] = Some(res);
    }

    let mut total = 0usize;
    let mut files = Vec::with_capacity(urls.len());
    let mut used_names = HashSet::new();

    for ((idx, (raw_name, _)), slot) in urls.into_iter().enumerate().zip(downloaded) {
        let remaining = limits.max_total_bytes.saturating_sub(total);
        if remaining == 0 {
            warnings.push(format!(
                "Skipped attachment '{raw_name}': total staging budget ({} bytes) reached.",
                limits.max_total_bytes
            ));
            continue;
        }
        match slot.expect("all download slots populated") {
            Ok(data) => {
                if data.len() > remaining {
                    warnings.push(format!(
                        "Skipped attachment '{raw_name}': {} bytes exceeds remaining total staging budget ({remaining} bytes).",
                        data.len()
                    ));
                    continue;
                }
                total = total.saturating_add(data.len());
                let name = unique_staged_name(&raw_name, idx, &mut used_names);
                files.push(StagedAttachment { name, data });
            }
            Err(err) => {
                warn!(filename = %raw_name, "failed downloading staged attachment: {err:#}");
                warnings.push(format!(
                    "Could not download attachment '{raw_name}': {err:#}"
                ));
            }
        }
    }

    Ok(StagedAttachments { files, warnings })
}

/// Sanitizes an attachment filename into a safe, unique relative filename for `/work/inputs/`
/// or `<job>/inputs/`.
pub fn unique_staged_name(raw: &str, idx: usize, used: &mut HashSet<String>) -> String {
    let base: String = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let candidate = if base.is_empty() || base.starts_with('.') {
        format!("input_{idx}.bin")
    } else {
        base
    };
    if used.insert(candidate.clone()) {
        return candidate;
    }
    let numbered = format!("{idx}_{candidate}");
    if used.insert(numbered.clone()) {
        return numbered;
    }
    for n in 2..=99 {
        let alt = format!("{idx}_{n}_{candidate}");
        if used.insert(alt.clone()) {
            return alt;
        }
    }
    format!("{idx}_{}_{candidate}", fastrand::u32(..))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_pictures_become_pngs() {
        assert_eq!(
            png_link(
                "https://cdn.discordapp.com/avatars/1/abc.webp?size=1024",
                512
            ),
            "https://cdn.discordapp.com/avatars/1/abc.png?size=512"
        );
        assert_eq!(
            png_link(
                "https://cdn.discordapp.com/guilds/2/users/1/avatars/a_abc.gif?size=1024",
                512
            ),
            "https://cdn.discordapp.com/guilds/2/users/1/avatars/a_abc.png?size=512"
        );
        assert_eq!(
            png_link("https://cdn.discordapp.com/embed/avatars/3.png", 256),
            "https://cdn.discordapp.com/embed/avatars/3.png?size=256"
        );
    }
    use serde_json::json;
    use twilight_model::channel::Attachment;
    use twilight_model::channel::message::Embed;

    fn attachment(url: &str, content_type: Option<&str>) -> Attachment {
        serde_json::from_value(json!({
            "id": "1", "filename": "file", "size": 10, "url": url, "proxy_url": url,
            "content_type": content_type,
        }))
        .unwrap()
    }

    fn embed(mut value: serde_json::Value) -> Embed {
        // Discord always says what kind of embed it is.
        if value.get("type").is_none() {
            value["type"] = json!("rich");
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn finds_youtube_videos() {
        let watch = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string());
        for link in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=0s",
            "https://youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
        ] {
            assert_eq!(youtube_link(link), watch, "{link}");
        }
        for link in [
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/playlist?list=PL123",
            "https://www.youtube.com/watch?v=short",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "not a link",
        ] {
            assert_eq!(youtube_link(link), None, "{link}");
        }

        // Links that start partway keep where.
        let at_90 = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=90".to_string());
        for link in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=90s",
            "https://youtu.be/dQw4w9WgXcQ?t=90",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s",
            "https://www.youtube.com/embed/dQw4w9WgXcQ?start=90",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=1m30s",
        ] {
            assert_eq!(youtube_link(link), at_90, "{link}");
        }
        assert_eq!(seconds("1h2m3s"), Some(3723));
        assert_eq!(seconds("1x"), None);
        assert_eq!(seconds("999999999999999999h"), None);
        assert_eq!(seconds("18446744073709551615s1s"), None);
        assert_eq!(
            youtube_link("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=999999999999999999h"),
            watch
        );
        assert_eq!(
            youtube_start("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=90"),
            Some(("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 90))
        );
        assert_eq!(youtube_start(watch.as_deref().unwrap()), None);
    }

    #[test]
    fn classifies_by_content_type_then_extension() {
        assert_eq!(
            classify(Some("image/png"), "https://x/file"),
            Some((MediaKind::Image, "image/png"))
        );
        assert_eq!(
            classify(Some("video/quicktime"), "https://x/a.png"),
            Some((MediaKind::Video, "video/quicktime"))
        );
        // Discord's content type wins over a misleading name.
        assert_eq!(classify(Some("text/plain"), "https://x/a.png"), None);
        assert_eq!(
            classify(None, "https://cdn.x/a/B.JPG?ex=1&hm=2"),
            Some((MediaKind::Image, "image/jpeg"))
        );
        assert_eq!(
            classify(None, "https://x/a.gif"),
            Some((MediaKind::Gif, "image/gif"))
        );
        assert_eq!(
            classify(Some("image/heic"), "https://x/IMG_0001"),
            Some((MediaKind::Image, "image/heic"))
        );
        assert_eq!(
            classify(None, "https://x/scan.tif"),
            Some((MediaKind::Image, "image/tiff"))
        );
        assert_eq!(classify(None, "https://x/watch?v=1"), None);
        assert_eq!(classify(None, "not a url.png"), None);
    }

    #[test]
    fn finds_links_in_text() {
        assert_eq!(
            links("see <https://a.com/x.png> and (http://b.com/y.mp4). also https://c.com/z.gif!"),
            [
                "https://a.com/x.png",
                "http://b.com/y.mp4",
                "https://c.com/z.gif"
            ]
        );
        assert!(links("no links here").is_empty());
        assert_eq!(
            links("||https://x.com/a/status/123|| **https://b.com/c** `https://d.com/e`"),
            [
                "https://x.com/a/status/123",
                "https://b.com/c",
                "https://d.com/e"
            ]
        );
    }

    #[test]
    fn finds_links_that_get_previews() {
        let mut msg = crate::util::discord::test_message(json!({}));
        msg.content =
            "<https://a.com/x> https://b.com/y and https://b.com/y (https://c.com)".into();
        assert_eq!(preview_links(&msg), ["https://b.com/y", "https://c.com"]);
        msg.content = "only <https://a.com/x> here".into();
        assert!(preview_links(&msg).is_empty());
        // Previews turned off for the whole message.
        msg.content = "https://b.com/y".into();
        msg.flags = Some(MessageFlags::SUPPRESS_EMBEDS);
        assert!(preview_links(&msg).is_empty());
    }

    #[test]
    fn preview_links_skips_discord_jump_and_raw_api_links() {
        let mut msg = crate::util::discord::test_message(json!({}));
        msg.content = "\
            https://discord.com/channels/1/2/3 \
            https://ptb.discord.com/channels/1/2/3 \
            https://canary.discord.com/channels/1/2/3 \
            https://discordapp.com/channels/1/2/3 \
            https://discord.com/channels/@me/2/3 \
            https://example.com/data.json?dl=1 \
            https://example.com/report.csv \
            https://example.com/notes.txt \
            https://example.com/feed.xml \
            https://example.com/cfg.yaml \
            https://example.com/cfg.yml \
            https://example.com/archive.zip \
            https://example.com/archive.tar.gz \
            https://example.com/paper.pdf \
            https://example.com/blob.bin \
            https://api.github.com/repos/vivy/vivy \
            https://example.com/api/v1/users \
            https://raw.githubusercontent.com/org/repo/main/README \
            https://example.com/article \
            https://www.youtube.com/watch?v=dQw4w9WgXcQ \
            https://discord.com/blog/announcement \
            https://example.com/cat.png"
            .into();
        assert_eq!(
            preview_links(&msg),
            [
                "https://example.com/article",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "https://discord.com/blog/announcement",
                "https://example.com/cat.png",
            ]
        );
    }

    #[test]
    fn finds_media_everywhere_once() {
        let mut msg = crate::util::discord::test_message(json!({}));
        msg.content =
            "look https://site.com/cat.png https://cdn.discordapp.com/a/1/pic.png?ex=2".into();
        msg.attachments = vec![
            attachment(
                "https://cdn.discordapp.com/a/1/pic.png?ex=1",
                Some("image/png"),
            ),
            attachment(
                "https://cdn.discordapp.com/a/2/clip.mov",
                Some("video/quicktime"),
            ),
            attachment(
                "https://cdn.discordapp.com/a/3/notes.txt",
                Some("text/plain"),
            ),
        ];
        msg.embeds = vec![
            // The preview of the cat link: same file, downloaded through Discord's proxy.
            embed(json!({
                "url": "https://site.com/cat.png",
                "image": {"url": "https://site.com/cat.png", "proxy_url": "https://proxy/cat.png"},
            })),
            // A GIF from the picker: Klipy's video link has no extension, but gifv means MP4.
            embed(json!({
                "type": "gifv",
                "url": "https://klipy.com/gifs/dance",
                "provider": {"name": "KLIPY", "url": "https://klipy.com"},
                "thumbnail": {"url": "https://static.klipy.com/ii/dance.webp"},
                "video": {"url": "https://static.klipy.com/ii/dance", "proxy_url": "https://proxy/dance.mp4"},
            })),
            // A YouTube link: the video is a player page, so the thumbnail is what's kept.
            embed(json!({
                "type": "video",
                "thumbnail": {"url": "https://i.ytimg.com/vi/x/hqdefault.jpg"},
                "video": {"url": "https://www.youtube.com/embed/x"},
            })),
        ];

        let found = find_media(&msg);
        let urls: Vec<&str> = found.iter().map(|m| m.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://cdn.discordapp.com/a/1/pic.png?ex=1",
                "https://cdn.discordapp.com/a/2/clip.mov",
                "https://proxy/cat.png",
                "https://proxy/dance.mp4",
                "https://i.ytimg.com/vi/x/hqdefault.jpg",
            ]
        );
        assert_eq!(found[1].kind, MediaKind::Video);
        assert_eq!(
            (found[3].kind, found[3].mime),
            (MediaKind::Video, "video/mp4")
        );
    }

    #[test]
    fn finds_other_files() {
        let mut msg = crate::util::discord::test_message(json!({}));
        msg.attachments = vec![
            attachment("https://cdn.discordapp.com/a/1/pic.png", Some("image/png")),
            attachment(
                "https://cdn.discordapp.com/a/2/notes.txt",
                Some("text/plain; charset=utf-8"),
            ),
            attachment("https://cdn.discordapp.com/a/3/data.bin", None),
        ];
        let files = find_files(&msg);
        let found: Vec<(&str, &str)> = files
            .iter()
            .map(|f| (f.url.as_str(), f.mime.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("https://cdn.discordapp.com/a/2/notes.txt", "text/plain"),
                (
                    "https://cdn.discordapp.com/a/3/data.bin",
                    "application/octet-stream"
                ),
            ]
        );
    }

    /// Serves `body` once over plain HTTP and returns its URL.
    async fn serve_once(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        format!("http://{address}/file.png")
    }

    #[tokio::test]
    async fn first_frame_of_a_gif() {
        let mut gif = Vec::new();
        image::RgbImage::new(4, 3)
            .write_to(&mut std::io::Cursor::new(&mut gif), image::ImageFormat::Gif)
            .unwrap();
        let png = first_frame_png(gif).await.unwrap();
        let picture = image::load_from_memory(&png).unwrap();
        assert_eq!((picture.width(), picture.height()), (4, 3));
        assert!(first_frame_png(b"not a gif".to_vec()).await.is_err());
    }

    #[tokio::test]
    async fn download_respects_the_limit() {
        let client = reqwest::Client::new();
        let url = serve_once(vec![7; 100]).await;
        assert_eq!(fetch(&client, &url, 100).await.unwrap(), vec![7; 100]);

        let url = serve_once(vec![7; 101]).await;
        let err = fetch(&client, &url, 100).await.unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");
    }

    #[tokio::test]
    async fn download_refuses_local_addresses() {
        let url = serve_once(vec![7; 10]).await;
        let err = download(&url, 100).await.unwrap_err();
        assert!(err.to_string().contains("private"), "{err}");
        // A name that leads to this machine is refused when it's looked up.
        let err = fetch(safe_client(), "http://localhost:1/x.png", 100)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("private"), "{err:#}");
    }

    #[test]
    fn checks_addresses() {
        for bad in [
            "http://127.0.0.1/x",
            "http://localhost:8080/",
            "http://LOCALHOST./",
            "http://admin.localhost/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://2130706433/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
            "http://192.0.0.8/",
            "http://198.18.0.1/",
            "http://198.19.255.255/",
            "http://[::127.0.0.1]/",
            "http://[::a00:1]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[2002:7f00:1::]/",
            "http://[2002:c0a8:101::1]/",
            "file:///etc/passwd",
            "ftp://example.com/x",
        ] {
            assert!(check_url(bad).is_err(), "{bad} should be refused");
        }
        for good in [
            "https://cdn.discordapp.com/a.png",
            "http://8.8.8.8/",
            "https://[2606:4700::1111]/",
            "http://198.20.0.1/",
            "http://192.0.1.1/",
            "http://[64:ff9b::808:808]/",
            "http://[2002:808:808::]/",
        ] {
            assert!(check_url(good).is_ok(), "{good} should be allowed");
        }
    }

    #[test]
    fn data_url() {
        let image = ModelImage::new("image/png", vec![1, 2, 3]);
        assert_eq!(image.data_url(), "data:image/png;base64,AQID");
    }

    #[test]
    fn images_are_named_by_their_bytes() {
        let image = |mime, data: &[u8]| ModelImage::new(mime, data.to_vec());
        // FNV-1a of "a" is e40c292c.
        assert_eq!(image("image/png", b"a").file_name(), "image-e40c292c.png");
        assert_eq!(image("image/jpeg", b"a").file_name(), "image-e40c292c.jpeg");
        assert_ne!(
            image("image/png", b"a").file_name(),
            image("image/png", b"b").file_name()
        );
    }

    fn png(width: u32, height: u32) -> ModelImage {
        let picture = image::DynamicImage::new_rgb8(width, height);
        let mut data = Vec::new();
        picture
            .write_to(
                &mut std::io::Cursor::new(&mut data),
                image::ImageFormat::Png,
            )
            .unwrap();
        ModelImage::new("image/png", data)
    }

    #[tokio::test]
    async fn big_pictures_are_shrunk_small_ones_kept() {
        let small = png(300, 200);
        assert_eq!(shrink(small.clone(), 512).await.unwrap(), small);
        let shrunk = shrink(png(2000, 1000), 512).await.unwrap();
        let picture = image::load_from_memory(&shrunk.data).unwrap();
        assert_eq!((picture.width(), picture.height()), (512, 256));
        assert_eq!(shrunk.mime, "image/png");
    }

    #[tokio::test]
    async fn decode_or_convert_validates_magic_bytes() {
        for bad in [
            b"<!doctype html><html><body>404</body></html>".as_slice(),
            b"just plain text",
            b"",
            // An MP4 video header is not a still HEIC/AVIF picture.
            b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00",
        ] {
            let err = decode_or_convert_image(bad.to_vec()).await.unwrap_err();
            assert!(
                err.to_string().contains("isn't a picture"),
                "unexpected error for {bad:?}: {err}"
            );
        }

        // Valid PNG passes through with its detected MIME.
        let valid = png(4, 3);
        let decoded = decode_or_convert_image((*valid.data).clone())
            .await
            .unwrap();
        assert_eq!(decoded.mime, "image/png");
        assert_eq!(decoded.data, valid.data);

        // HEIC/HEIF/AVIF ftyp headers are recognized for conversion.
        assert!(is_heif_or_avif(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"));
        assert!(is_heif_or_avif(b"\x00\x00\x00\x18ftypmif1\x00\x00\x00\x00"));
        assert!(is_heif_or_avif(b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00"));
        assert!(!is_heif_or_avif(
            b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00"
        ));
        assert!(!is_heif_or_avif(b"short"));
    }

    #[test]
    fn decode_bounded_enforces_limits() {
        let small = png(8, 6);
        let picture = decode_bounded(&small.data).unwrap();
        assert_eq!((picture.width(), picture.height()), (8, 6));

        // Wider than MAX_IMAGE_SIDE (8192) is refused before allocating.
        let too_wide = png(MAX_IMAGE_SIDE + 1, 1);
        assert!(decode_bounded(&too_wide.data).is_err());
    }

    #[tokio::test]
    async fn prepare_for_model_passes_small_and_shrinks_large() {
        let small = png(320, 240);
        let small_ptr = Arc::clone(&small.data);
        let prepared_small = prepare_for_model(small).await.unwrap();
        assert!(Arc::ptr_eq(&prepared_small.data, &small_ptr));
        assert_eq!(prepared_small.mime, "image/png");

        // Oversized dimensions shrink preserving aspect ratio to MAX_TOOL_IMAGE_SIDE.
        let wide = png(MAX_TOOL_IMAGE_SIDE * 2, MAX_TOOL_IMAGE_SIDE);
        let prepared_wide = prepare_for_model(wide).await.unwrap();
        let decoded = decode_bounded(&prepared_wide.data).unwrap();
        assert_eq!(
            (decoded.width(), decoded.height()),
            (MAX_TOOL_IMAGE_SIDE, MAX_TOOL_IMAGE_SIDE / 2)
        );
        assert!(prepared_wide.data.len() <= MAX_TOOL_IMAGE_BYTES);

        // Oversized byte count (> 3.5 MiB) re-encodes as JPEG under MAX_TOOL_IMAGE_BYTES.
        let mut seed = 42u32;
        let noise = image::RgbImage::from_fn(1500, 1200, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let mut noisy_png = Vec::new();
        noise
            .write_to(
                &mut std::io::Cursor::new(&mut noisy_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        assert!(noisy_png.len() > MAX_TOOL_IMAGE_BYTES);
        let prepared_noisy = prepare_for_model(ModelImage::new("image/png", noisy_png))
            .await
            .unwrap();
        assert_eq!(prepared_noisy.mime, "image/jpeg");
        assert!(prepared_noisy.data.len() <= MAX_TOOL_IMAGE_BYTES);

        // Invalid bytes return Err.
        assert!(
            prepare_for_model(ModelImage::new("image/png", b"not an image".to_vec()))
                .await
                .is_err()
        );
    }

    #[test]
    fn voice_message_detection_and_attachment() {
        let mut msg = crate::util::discord::test_message(json!({
            "content": "",
            "flags": MessageFlags::IS_VOICE_MESSAGE.bits(),
            "attachments": [{
                "id": "1",
                "filename": "voice-message.ogg",
                "size": 1234,
                "url": "https://cdn.discordapp.com/attachments/1/2/voice-message.ogg",
                "proxy_url": "https://cdn.discordapp.com/attachments/1/2/voice-message.ogg",
                "content_type": "audio/ogg; codecs=opus"
            }]
        }));
        assert!(is_voice_message(&msg));
        let found = find_voice_message(&msg).unwrap();
        assert_eq!(found.name, "voice-message.ogg");
        assert_eq!(found.mime, "audio/ogg");
        // Voice attachments are not duplicated as generic files.
        assert!(find_files(&msg).is_empty());

        // Without IS_VOICE_MESSAGE, an ogg attachment is a normal file, not a voice message.
        msg.flags = None;
        assert!(!is_voice_message(&msg));
        assert!(find_voice_message(&msg).is_none());
        assert_eq!(find_files(&msg).len(), 1);
    }

    #[test]
    fn image_mime_for_supports_png_jpg_webp_and_gif() {
        assert_eq!(image_mime_for("chart.png"), Some("image/png"));
        assert_eq!(image_mime_for("sub/PHOTO.JPG"), Some("image/jpeg"));
        assert_eq!(image_mime_for("pic.jpeg"), Some("image/jpeg"));
        assert_eq!(image_mime_for("shot.webp"), Some("image/webp"));
        assert_eq!(image_mime_for("anim.GIF"), Some("image/gif"));
        assert_eq!(image_mime_for("report.pdf"), None);
        assert_eq!(image_mime_for("noext"), None);
    }

    #[test]
    fn unique_staged_name_sanitizes_and_deduplicates() {
        let mut used = HashSet::new();
        assert_eq!(
            unique_staged_name("../../evil/my video (1).mp4", 0, &mut used),
            "my_video__1_.mp4"
        );
        assert_eq!(
            unique_staged_name("my video (1).mp4", 1, &mut used),
            "1_my_video__1_.mp4"
        );
        assert_eq!(unique_staged_name(".hidden", 2, &mut used), "input_2.bin");
    }

    #[tokio::test]
    async fn stage_attachments_handles_missing_routine_message_and_partial_failures() {
        let limits = StageAttachmentLimits {
            max_files: 4,
            max_file_bytes: 1024,
            max_total_bytes: 2048,
        };

        // Missing triggering message (e.g. synthetic routine ID) warns instead of failing.
        let staged = stage_discord_attachments_with(
            MessageId::new(999),
            true,
            &[],
            limits,
            |_mid| async { Err(anyhow::anyhow!("unknown message")) },
            |_url, _cap| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(staged.files.is_empty());
        assert_eq!(staged.warnings.len(), 1);
        assert!(staged.warnings[0].contains("999"));

        // Invalid explicit message IDs still return an error.
        let bad = stage_discord_attachments_with(
            MessageId::new(1),
            false,
            &["not-a-number".to_string()],
            limits,
            |_mid| async { unreachable!() },
            |_url, _cap| async { unreachable!() },
        )
        .await;
        assert!(bad.is_err());

        // Zero ID is rejected safely without panicking.
        let zero = stage_discord_attachments_with(
            MessageId::new(1),
            false,
            &["0".to_string()],
            limits,
            |_mid| async { unreachable!() },
            |_url, _cap| async { unreachable!() },
        )
        .await;
        assert!(zero.is_err());

        // One failed download emits a structured warning while keeping valid downloads.
        let msg = crate::util::discord::test_message(json!({
            "id": "10",
            "content": "here",
            "attachments": [
                {
                    "id": "1",
                    "filename": "good.csv",
                    "size": 5,
                    "url": "https://cdn.discordapp.com/attachments/1/1/good.csv",
                    "proxy_url": "https://cdn.discordapp.com/attachments/1/1/good.csv"
                },
                {
                    "id": "2",
                    "filename": "broken.png",
                    "size": 5,
                    "url": "https://cdn.discordapp.com/attachments/1/2/broken.png",
                    "proxy_url": "https://cdn.discordapp.com/attachments/1/2/broken.png"
                }
            ]
        }));
        let res = stage_discord_attachments_with(
            MessageId::new(10),
            true,
            &[],
            limits,
            move |_mid| {
                let m = msg.clone();
                async move { Ok(m) }
            },
            |url, _cap| async move {
                if url.contains("broken.png") {
                    anyhow::bail!("HTTP 403")
                } else {
                    Ok(b"a,b\n1".to_vec())
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.files[0].name, "good.csv");
        assert_eq!(res.files[0].data, b"a,b\n1");
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].contains("broken.png"));
    }

    #[tokio::test]
    async fn shrink_image_downscales_reencodes_and_skips_noops() {
        // Fits both side and byte caps -> None (no-op).
        let small = png(100, 50);
        assert_eq!(
            shrink_image(Arc::clone(&small.data), small.mime, 2000, 5 * 1024 * 1024).await,
            None
        );

        // Non-image bytes within max_bytes -> None (no-op).
        assert_eq!(
            shrink_image(
                Arc::new(b"not a picture".to_vec()),
                "image/png",
                2000,
                5 * 1024 * 1024
            )
            .await,
            None
        );

        // Oversized dimensions -> resized JPEG fitting max_side and max_bytes.
        let wide = png(4000, 1000);
        let smaller = shrink_image(Arc::clone(&wide.data), wide.mime, 2000, 5 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(smaller.mime, "image/jpeg");
        assert!(smaller.data.len() <= 5 * 1024 * 1024);
        let decoded = image::load_from_memory(&smaller.data).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2000, 500));

        // Dimensions fit, but byte size exceeds max_bytes -> re-encoded as JPEG under max_bytes.
        let mut seed = 1u32;
        let noise = image::RgbImage::from_fn(1200, 900, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let mut noisy_png = Vec::new();
        noise
            .write_to(
                &mut std::io::Cursor::new(&mut noisy_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let tight_bytes = noisy_png.len() / 2;
        let compressed = shrink_image(Arc::new(noisy_png), "image/png", 2000, tight_bytes)
            .await
            .unwrap();
        assert_eq!(compressed.mime, "image/jpeg");
        assert!(compressed.data.len() <= tight_bytes);

        // Animated GIF is non-resizable -> None even if larger than max_side/max_bytes.
        let mut anim_gif = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut anim_gif);
            let f1 = image::Frame::new(image::RgbaImage::new(64, 64));
            let f2 = image::Frame::new(image::RgbaImage::new(64, 64));
            encoder.encode_frames([f1, f2]).unwrap();
        }
        assert_eq!(
            shrink_image(Arc::new(anim_gif), "image/gif", 16, 100).await,
            None
        );
    }

    #[tokio::test]
    async fn data_url_async_handles_small_and_large_payloads() {
        let small = ModelImage::new("image/png", vec![1, 2, 3]);
        assert_eq!(small.data_url_async().await, small.data_url());

        let large_bytes = vec![0xab; ASYNC_BASE64_THRESHOLD + 1024];
        let large = ModelImage::new("image/jpeg", large_bytes);
        assert_eq!(large.data_url_async().await, large.data_url());
    }

    #[tokio::test]
    async fn load_small_uses_bounded_layout_for_gifs_and_shrinks_images() {
        use std::process::Stdio;
        let dir = tempfile::tempdir().unwrap();
        let gif_path = dir.path().join("long.gif");
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=128x96:rate=10",
                "-t",
                "4",
            ])
            .arg(&gif_path)
            .stdin(Stdio::null())
            .status()
            .await
            .expect("ffmpeg must be installed to run this test");
        assert!(status.success());
        let gif_bytes = tokio::fs::read(&gif_path).await.unwrap();
        let media = Media {
            url: "https://example.com/long.gif".into(),
            kind: MediaKind::Gif,
            mime: "image/gif",
        };
        let grids = load_small_from_bytes(&media, gif_bytes, 512, 1)
            .await
            .unwrap();
        assert_eq!(grids.len(), 1);
        let (w, h) = image_dimensions(&grids[0].data).unwrap();
        assert!(w <= 512 && h <= 512, "bounded grid was {w}x{h}");

        // Still images larger than max_side are still shrunk.
        let big = png(1200, 600);
        let still_media = Media {
            url: "https://example.com/big.png".into(),
            kind: MediaKind::Image,
            mime: "image/png",
        };
        let small = load_small_from_bytes(&still_media, (*big.data).clone(), 512, 1)
            .await
            .unwrap();
        assert_eq!(small.len(), 1);
        assert_eq!(image_dimensions(&small[0].data), Some((512, 256)));

        assert!(
            load_small_from_bytes(&still_media, (*big.data).clone(), 512, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn stage_attachments_parallel_preserves_order_and_enforces_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let msg = crate::util::discord::test_message(json!({
            "id": "10",
            "content": "files",
            "attachments": [
                {
                    "id": "1",
                    "filename": "first.bin",
                    "size": 6,
                    "url": "https://cdn.discordapp.com/attachments/1/1/first.bin",
                    "proxy_url": "https://cdn.discordapp.com/attachments/1/1/first.bin"
                },
                {
                    "id": "2",
                    "filename": "second.bin",
                    "size": 6,
                    "url": "https://cdn.discordapp.com/attachments/1/2/second.bin",
                    "proxy_url": "https://cdn.discordapp.com/attachments/1/2/second.bin"
                },
                {
                    "id": "3",
                    "filename": "third.bin",
                    "size": 6,
                    "url": "https://cdn.discordapp.com/attachments/1/3/third.bin",
                    "proxy_url": "https://cdn.discordapp.com/attachments/1/3/third.bin"
                }
            ]
        }));
        let limits = StageAttachmentLimits {
            max_files: 4,
            max_file_bytes: 10,
            max_total_bytes: 12,
        };
        let res = stage_discord_attachments_with(
            MessageId::new(10),
            true,
            &[],
            limits,
            move |_mid| {
                let m = msg.clone();
                async move { Ok(m) }
            },
            |url, _cap| {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    // First finishes slowest, third finishes fastest, to prove order preservation.
                    let delay_ms = if url.contains("first") {
                        30
                    } else if url.contains("second") {
                        15
                    } else {
                        5
                    };
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    if url.contains("first") {
                        Ok(b"111111".to_vec())
                    } else if url.contains("second") {
                        Ok(b"222222".to_vec())
                    } else {
                        Ok(b"333333".to_vec())
                    }
                }
            },
        )
        .await
        .unwrap();

        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "expected concurrent attachment downloads"
        );
        assert_eq!(res.files.len(), 2);
        assert_eq!(res.files[0].name, "first.bin");
        assert_eq!(res.files[0].data, b"111111");
        assert_eq!(res.files[1].name, "second.bin");
        assert_eq!(res.files[1].data, b"222222");
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].contains("third.bin"));
    }
}
