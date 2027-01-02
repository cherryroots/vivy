//! AI Image Detection (`ai_detect`): right-click `Apps → Detect AI` on any message with images
//! to inspect local provenance/C2PA/generator metadata, run Sightengine's pixel-level AI
//! classifier (when configured), and query Google Vertex AI Verify AI / SynthID (when allowlisted).
//!
//! Results are returned ephemerally to the requester with a single-use `📢 Share to Channel`
//! button (bounded FIFO cache, requester-only, deleted-message fallback).

pub mod metadata;
pub mod providers;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;
use futures::future::join_all;
use reqwest::Url;
use serde::Deserialize;
use tracing::warn;
use twilight_model::channel::message::component::{ButtonStyle, Component};

use self::metadata::{MetadataReport, ProvenanceVerdict};
use self::providers::{
    ProviderConfig, SightengineOutcome, SightengineReport, SynthIdOutcome, SynthIdReport,
};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, Feature, Respond as _, Result, user_error,
};
use crate::util::discord::{
    ChannelId, Draft, Message, MessageId, UserId, button, buttons, emoji, error_status, no_pings,
};
use crate::util::media;

/// Default maximum number of images inspected per message.
pub const DEFAULT_MAX_IMAGES: usize = 4;
/// Default maximum size in bytes downloaded per image (20 MiB).
pub const DEFAULT_MAX_BYTES: usize = 20 * 1024 * 1024;
/// Hard character budget for formatted reports, leaving room for share attribution under
/// Discord's 2,000-character message limit.
pub const REPORT_CHAR_BUDGET: usize = 1900;

const MAX_SHARE_CACHE: usize = 128;
const SHARE_ACTION_PREFIX: &str = "share:";
const MAX_SIGNAL_CHARS: usize = 96;
const MAX_ERROR_CHARS: usize = 120;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "avif", "heic", "heif", "bmp", "tif", "tiff",
];
const NON_IMAGE_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "webm", "mkv", "avi", "m4v", "wmv", "flv", "mp3", "wav", "ogg", "flac", "m4a",
    "aac", "opus", "pdf", "txt", "zip", "tar", "gz", "json", "csv", "md",
];

/// `[features.ai_detect]` settings in `config.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Maximum number of images checked per message.
    pub max_images: usize,
    /// Maximum bytes downloaded per image.
    pub max_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_images: DEFAULT_MAX_IMAGES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// Reads `[features.ai_detect]` settings, falling back to defaults.
pub fn settings(ctx: &BotCtx) -> Settings {
    ctx.config
        .feature::<Settings>("ai_detect")
        .unwrap_or_default()
}

pub struct AiDetect;

#[async_trait]
impl Feature for AiDetect {
    fn name(&self) -> &'static str {
        "ai_detect"
    }

    fn commands(&self) -> Vec<Command> {
        vec![detect_ai()]
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if let Some(token) = action.strip_prefix(SHARE_ACTION_PREFIX) {
            return handle_share(ctx, interaction, token).await;
        }
        Ok(())
    }
}

/// "Detect AI" right-click message App command (works in guilds and DMs).
pub fn detect_ai() -> Command {
    Command::message("Detect AI", |ctx| Box::pin(run(ctx)))
}

// ---------------------------------------------------------------------------------------
// Image extraction
// ---------------------------------------------------------------------------------------

/// One image candidate extracted from a Discord message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTarget {
    /// Raw image URL (never Discord's `proxy_url`) so original C2PA/EXIF/PNG metadata is intact.
    pub url: String,
    pub filename: String,
    pub content_type: String,
}

/// Extracts up to `max_images` unique image targets from a Discord message: attachments first
/// (using raw `a.url`, never `a.proxy_url`), then embed images (`embed.image.url`, and
/// `embed.thumbnail.url` when `embed.kind == "image"`).
pub fn collect_images(msg: &Message, max_images: usize) -> Vec<ImageTarget> {
    collect_images_counted(msg, max_images).0
}

/// Like [`collect_images`], also returning how many additional images were skipped past
/// `max_images`.
fn collect_images_counted(msg: &Message, max_images: usize) -> (Vec<ImageTarget>, usize) {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0usize;

    let mut push_target = |url: &str, filename: String, content_type: String| {
        if url.trim().is_empty() {
            return;
        }
        if !seen.insert(dedup_key(url)) {
            return;
        }
        if targets.len() >= max_images {
            skipped += 1;
            return;
        }
        targets.push(ImageTarget {
            url: url.to_string(),
            filename,
            content_type,
        });
    };

    for attachment in &msg.attachments {
        if let Some(content_type) = classify_attachment_image(attachment) {
            let filename = if attachment.filename.trim().is_empty() {
                filename_from_url(&attachment.url)
            } else {
                attachment.filename.clone()
            };
            // Always use raw `attachment.url`, NOT `attachment.proxy_url`, so Discord preserves
            // original C2PA/EXIF/PNG metadata chunks.
            push_target(&attachment.url, filename, content_type);
        }
    }

    for embed in &msg.embeds {
        if let Some(image) = &embed.image
            && !has_non_image_extension(&image.url)
        {
            let filename = filename_from_url(&image.url);
            let content_type = mime_from_name(&filename)
                .unwrap_or("image/jpeg")
                .to_string();
            push_target(&image.url, filename, content_type);
        }
        if embed.kind == "image"
            && let Some(thumb) = &embed.thumbnail
            && !has_non_image_extension(&thumb.url)
        {
            let filename = filename_from_url(&thumb.url);
            let content_type = mime_from_name(&filename)
                .unwrap_or("image/jpeg")
                .to_string();
            push_target(&thumb.url, filename, content_type);
        }
    }

    (targets, skipped)
}

fn classify_attachment_image(attachment: &twilight_model::channel::Attachment) -> Option<String> {
    let base_mime = attachment
        .content_type
        .as_deref()
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    if let Some(ref mime) = base_mime {
        if mime.starts_with("image/") {
            return Some(mime.clone());
        }
        if mime.starts_with("video/") || mime.starts_with("audio/") {
            return None;
        }
    }

    let ext = extension_of(&attachment.filename).or_else(|| extension_from_url(&attachment.url));
    if let Some(ext) = ext.as_deref() {
        if IMAGE_EXTENSIONS.contains(&ext) {
            return Some(mime_from_extension(ext).to_string());
        }
        if NON_IMAGE_EXTENSIONS.contains(&ext) {
            return None;
        }
    }

    // Fallback: Discord reports `width` and `height` on uploaded images (videos were already
    // excluded by content_type and extension checks above).
    if attachment.width.is_some() && attachment.height.is_some() {
        return Some(
            base_mime
                .filter(|m| m.starts_with("image/"))
                .unwrap_or_else(|| "application/octet-stream".to_string()),
        );
    }

    None
}

fn has_non_image_extension(url: &str) -> bool {
    extension_from_url(url)
        .as_deref()
        .is_some_and(|ext| NON_IMAGE_EXTENSIONS.contains(&ext))
}

fn has_non_image_media(msg: &Message) -> bool {
    !msg.attachments.is_empty()
        || msg
            .embeds
            .iter()
            .any(|e| e.video.is_some() || matches!(e.kind.as_str(), "video" | "gifv"))
}

fn dedup_key(raw_url: &str) -> String {
    let Ok(mut url) = Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    url.set_fragment(None);
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if matches!(host.as_str(), "cdn.discordapp.com" | "media.discordapp.net") {
        format!("{host}{}", url.path())
    } else {
        url.to_string()
    }
}

fn extension_of(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let (_, ext) = base.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    (!clean.is_empty()).then_some(clean)
}

fn extension_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    extension_of(parsed.path())
}

fn filename_from_url(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.next_back())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "image.png".to_string())
}

fn mime_from_extension(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => "application/octet-stream",
    }
}

fn mime_from_name(name: &str) -> Option<&'static str> {
    let ext = extension_of(name)?;
    IMAGE_EXTENSIONS
        .contains(&ext.as_str())
        .then(|| mime_from_extension(&ext))
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------
// Detection pipeline
// ---------------------------------------------------------------------------------------

/// Combined result of local metadata inspection and remote AI detectors for one image.
#[derive(Debug)]
pub struct ImageAnalysis {
    pub filename: String,
    pub metadata: MetadataReport,
    pub sightengine: SightengineOutcome,
    pub synthid: SynthIdOutcome,
}

/// Per-image outcome in a message check (either analyzed or failed to download).
#[derive(Debug)]
pub enum ImageCheckResult {
    Analyzed(ImageAnalysis),
    DownloadError { filename: String, error: String },
}

/// Complete check outcome for a Discord message.
#[derive(Debug)]
pub struct MessageAnalysis {
    pub results: Vec<ImageCheckResult>,
    pub skipped_extra: usize,
    pub has_non_image_media: bool,
}

impl MessageAnalysis {
    /// Whether at least one image was downloaded and analyzed (so sharing makes sense).
    pub fn has_shareable_results(&self) -> bool {
        self.results
            .iter()
            .any(|r| matches!(r, ImageCheckResult::Analyzed(_)))
    }
}

/// Runs local metadata inspection (in `spawn_blocking`) concurrently with Sightengine and
/// Vertex AI Verify AI / SynthID checks against raw image bytes.
pub async fn analyze_bytes(
    client: &reqwest::Client,
    cfg: &ProviderConfig,
    bytes: Vec<u8>,
    filename: &str,
    content_type: &str,
) -> ImageAnalysis {
    let resolved_ct = if content_type.is_empty() || content_type == "application/octet-stream" {
        sniff_image_mime(&bytes).unwrap_or("application/octet-stream")
    } else {
        content_type
    };

    let shared = Arc::new(bytes);
    let meta_bytes = Arc::clone(&shared);
    let meta_fut = async move {
        tokio::task::spawn_blocking(move || metadata::inspect(&meta_bytes))
            .await
            .unwrap_or_else(|err| {
                warn!("metadata inspection task failed: {err}");
                MetadataReport {
                    verdict: ProvenanceVerdict::None,
                    generator: None,
                    has_c2pa: false,
                    signals: Vec::new(),
                }
            })
    };
    let sightengine_fut = providers::check_sightengine(client, cfg, &shared, filename, resolved_ct);
    let synthid_fut = providers::check_synthid(client, cfg, &shared, resolved_ct);

    let (metadata, sightengine, synthid) = tokio::join!(meta_fut, sightengine_fut, synthid_fut);
    ImageAnalysis {
        filename: filename.to_string(),
        metadata,
        sightengine,
        synthid,
    }
}

/// Downloads one image via Vivy's SSRF-safe downloader and analyzes its raw bytes.
pub async fn analyze_image(
    client: &reqwest::Client,
    cfg: &ProviderConfig,
    target: &ImageTarget,
    max_bytes: usize,
) -> Result<ImageAnalysis> {
    let bytes = media::download(&target.url, max_bytes)
        .await
        .with_context(|| format!("downloading {}", target.filename))?;
    Ok(analyze_bytes(client, cfg, bytes, &target.filename, &target.content_type).await)
}

/// Extracts up to `settings.max_images` images from `msg` and analyzes them concurrently.
pub async fn analyze_message(
    client: &reqwest::Client,
    cfg: &ProviderConfig,
    msg: &Message,
    settings: &Settings,
) -> MessageAnalysis {
    let max_images = settings.max_images.max(1);
    let (targets, skipped_extra) = collect_images_counted(msg, max_images);
    let has_non_image_media = has_non_image_media(msg);

    if targets.is_empty() {
        return MessageAnalysis {
            results: Vec::new(),
            skipped_extra: 0,
            has_non_image_media,
        };
    }

    let max_bytes = settings.max_bytes.max(1024);
    let futures = targets.into_iter().map(|target| async move {
        match analyze_image(client, cfg, &target, max_bytes).await {
            Ok(analysis) => ImageCheckResult::Analyzed(analysis),
            Err(err) => ImageCheckResult::DownloadError {
                filename: target.filename,
                error: sanitize_inline(&format!("{err:#}"), MAX_ERROR_CHARS),
            },
        }
    });
    let results = join_all(futures).await;

    MessageAnalysis {
        results,
        skipped_extra,
        has_non_image_media,
    }
}

// ---------------------------------------------------------------------------------------
// Report formatting (plain text, strictly <= REPORT_CHAR_BUDGET)
// ---------------------------------------------------------------------------------------

/// Computes the headline verdict for a single analyzed image.
pub fn verdict_label(analysis: &ImageAnalysis) -> String {
    if matches!(&analysis.metadata.verdict, ProvenanceVerdict::AiGenerated) {
        return "🤖 Confirmed AI".to_string();
    }
    if let SynthIdOutcome::Checked(ref synth) = analysis.synthid
        && synth.c2pa_genai
    {
        return "🤖 Confirmed AI".to_string();
    }
    if matches!(&analysis.metadata.verdict, ProvenanceVerdict::AiEdited) {
        return "🤖 Confirmed AI (edited)".to_string();
    }

    if let SightengineOutcome::Checked(ref se) = analysis.sightengine {
        let score = se.ai_generated.clamp(0.0, 1.0);
        let pct = (score * 100.0).round() as u32;
        if score >= 0.70 {
            return format!("🤖 Likely AI ({pct}%)");
        }
        if let SynthIdOutcome::Checked(ref synth) = analysis.synthid
            && synth.detected == Some(true)
        {
            return "🤖 Likely AI (Verify AI)".to_string();
        }
        if score >= 0.35 {
            return format!("❔ Inconclusive ({pct}%)");
        }
        return format!("✅ Likely real ({pct}%)");
    }

    if let SynthIdOutcome::Checked(ref synth) = analysis.synthid {
        return match synth.detected {
            Some(true) => "🤖 Likely AI (Verify AI)".to_string(),
            Some(false) => "✅ Likely real (Verify AI)".to_string(),
            None => "❔ Inconclusive (Verify AI)".to_string(),
        };
    }

    if matches!(&analysis.metadata.verdict, ProvenanceVerdict::CameraCapture) {
        return "✅ Camera metadata found".to_string();
    }

    "🔍 Metadata check only".to_string()
}

fn format_metadata_line(meta: &MetadataReport) -> String {
    let has_info = !matches!(&meta.verdict, ProvenanceVerdict::None)
        || meta.has_c2pa
        || meta.generator.is_some()
        || !meta.signals.is_empty();
    if !has_info {
        return "• **Metadata / C2PA:** None found (absent or stripped)".to_string();
    }

    let mut parts = Vec::new();
    if meta.has_c2pa {
        parts.push("C2PA present".to_string());
    }
    if let Some(ref gen_name) = meta.generator {
        let clean = sanitize_inline(gen_name, MAX_SIGNAL_CHARS);
        if !clean.is_empty() {
            parts.push(clean);
        }
    }
    match &meta.verdict {
        ProvenanceVerdict::AiGenerated if parts.is_empty() => {
            parts.push("AI-generated provenance".to_string());
        }
        ProvenanceVerdict::AiEdited => parts.push("AI-edited provenance".to_string()),
        ProvenanceVerdict::CameraCapture => parts.push("Camera capture".to_string()),
        ProvenanceVerdict::AiGenerated | ProvenanceVerdict::None => {}
    }

    for sig in meta.signals.iter().take(3) {
        let clean = sanitize_inline(sig, MAX_SIGNAL_CHARS);
        if clean.is_empty() {
            continue;
        }
        let dup = parts
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&clean));
        if !dup {
            parts.push(clean);
        }
    }

    format!("• **Metadata / C2PA:** {}", parts.join(" · "))
}

fn format_sightengine_line(outcome: &SightengineOutcome) -> String {
    match outcome {
        SightengineOutcome::Checked(se) => format_sightengine_checked(se),
        SightengineOutcome::NotConfigured => {
            "• **Pixel classifier (Sightengine):** Not configured (set `SIGHTENGINE_API_USER` & `SIGHTENGINE_API_SECRET` in `.env`)"
                .to_string()
        }
        SightengineOutcome::Error(err) => {
            let clean = sanitize_inline(err, MAX_ERROR_CHARS);
            format!("• **Pixel classifier (Sightengine):** Unavailable ({clean})")
        }
    }
}

fn format_sightengine_checked(se: &SightengineReport) -> String {
    let pct = (se.ai_generated.clamp(0.0, 1.0) * 100.0).round() as u32;
    let mut ranked: Vec<(&str, f64)> = se
        .generators
        .iter()
        .filter(|(_, score)| *score >= 0.05)
        .map(|(name, score)| (name.as_str(), score.clamp(0.0, 1.0)))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));

    let top: Vec<String> = ranked
        .into_iter()
        .take(3)
        .map(|(name, score)| {
            let gpct = (score * 100.0).round() as u32;
            format!("{} {gpct}%", sanitize_inline(name, 40))
        })
        .collect();

    if top.is_empty() {
        format!("• **Pixel classifier (Sightengine):** {pct}% AI-generated")
    } else {
        format!(
            "• **Pixel classifier (Sightengine):** {pct}% AI-generated ({})",
            top.join(", ")
        )
    }
}

fn format_synthid_line(outcome: &SynthIdOutcome) -> Option<String> {
    match outcome {
        SynthIdOutcome::Unavailable => None,
        SynthIdOutcome::Checked(report) => Some(format_synthid_checked(report)),
        SynthIdOutcome::Error(err) => {
            let clean = sanitize_inline(err, MAX_ERROR_CHARS);
            Some(format!("• **Verify AI (SynthID):** Unavailable ({clean})"))
        }
    }
}

fn format_synthid_checked(report: &SynthIdReport) -> String {
    let clean_label = sanitize_inline(&report.label, MAX_SIGNAL_CHARS);
    let base = if clean_label.is_empty() {
        match report.detected {
            Some(true) => "High AI likelihood".to_string(),
            Some(false) => "Low AI likelihood".to_string(),
            None => "Inconclusive".to_string(),
        }
    } else {
        clean_label
    };
    if let Some(ref c2pa_summary) = report.c2pa_summary {
        let clean_c2pa = sanitize_inline(c2pa_summary, MAX_SIGNAL_CHARS);
        if !clean_c2pa.is_empty() {
            return format!("• **Verify AI (SynthID):** {base} · {clean_c2pa}");
        }
    }
    if report.c2pa_present == Some(true) && !base.to_ascii_lowercase().contains("c2pa") {
        format!("• **Verify AI (SynthID):** {base} · C2PA valid")
    } else {
        format!("• **Verify AI (SynthID):** {base}")
    }
}

/// Formats a single [`ImageAnalysis`] as a concise plain-text report (strictly <=
/// [`REPORT_CHAR_BUDGET`] chars).
pub fn format_image_report(analysis: &ImageAnalysis) -> String {
    let name = sanitize_filename(&analysis.filename);
    let verdict = verdict_label(analysis);
    let mut out = format!(
        "**AI Image Check** — `{name}`\nVerdict: **{verdict}**\n{}\n{}",
        format_metadata_line(&analysis.metadata),
        format_sightengine_line(&analysis.sightengine),
    );
    if let Some(synth_line) = format_synthid_line(&analysis.synthid) {
        out.push('\n');
        out.push_str(&synth_line);
    }
    out.push_str(
        "\n-# Estimates aren't proof — platforms often strip metadata, and pixel classifiers can be wrong.",
    );
    clamp_report(&mut out, REPORT_CHAR_BUDGET);
    out
}

/// Formats a [`MessageAnalysis`] as a concise plain-text report (strictly <=
/// [`REPORT_CHAR_BUDGET`] chars).
pub fn format_message_report(analysis: &MessageAnalysis) -> String {
    if analysis.results.is_empty() {
        if analysis.has_non_image_media {
            return "Only images are supported right now (videos, audio, and other files aren't checked yet)."
                .to_string();
        }
        return "This message has no images to check.".to_string();
    }

    if analysis.results.len() == 1 && analysis.skipped_extra == 0 {
        return match &analysis.results[0] {
            ImageCheckResult::Analyzed(img) => format_image_report(img),
            ImageCheckResult::DownloadError { filename, error } => {
                let name = sanitize_filename(filename);
                let mut out =
                    format!("**AI Image Check** — `{name}`\n⚠️ Couldn't download image: {error}");
                clamp_report(&mut out, REPORT_CHAR_BUDGET);
                out
            }
        };
    }

    let total = analysis.results.len() + analysis.skipped_extra;
    let mut out = if analysis.skipped_extra > 0 {
        format!(
            "**AI Image Check** (first {} of {total} images)\n",
            analysis.results.len()
        )
    } else {
        format!("**AI Image Check** ({} images)\n", analysis.results.len())
    };

    for (idx, item) in analysis.results.iter().enumerate() {
        out.push('\n');
        let n = idx + 1;
        match item {
            ImageCheckResult::Analyzed(img) => {
                let name = sanitize_filename(&img.filename);
                let verdict = verdict_label(img);
                out.push_str(&format!("**{n}. `{name}`** — **{verdict}**\n"));
                out.push_str(&format_metadata_line(&img.metadata));
                out.push('\n');
                out.push_str(&format_sightengine_line(&img.sightengine));
                out.push('\n');
                if let Some(synth_line) = format_synthid_line(&img.synthid) {
                    out.push_str(&synth_line);
                    out.push('\n');
                }
            }
            ImageCheckResult::DownloadError { filename, error } => {
                let name = sanitize_filename(filename);
                out.push_str(&format!(
                    "**{n}. `{name}`** — **⚠️ Couldn't download** ({error})\n"
                ));
            }
        }
    }

    out.push_str(
        "\n-# Estimates aren't proof — platforms often strip metadata, and pixel classifiers can be wrong.",
    );
    clamp_report(&mut out, REPORT_CHAR_BUDGET);
    out
}

fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn sanitize_filename(raw: &str) -> String {
    let clean = sanitize_inline(raw, 60);
    if clean.is_empty() {
        "image".to_string()
    } else {
        clean
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn clamp_report(text: &mut String, limit: usize) {
    if text.chars().count() <= limit {
        return;
    }
    const SUFFIX: &str = "\n-# *(trimmed to fit)*";
    let suffix_len = SUFFIX.chars().count();
    let keep = limit.saturating_sub(suffix_len);
    let mut clipped: String = text.chars().take(keep).collect();
    if let Some(nl) = clipped.rfind('\n')
        && nl > clipped.len() / 2
    {
        clipped.truncate(nl);
    }
    clipped.push_str(SUFFIX);
    *text = clipped;
}

// ---------------------------------------------------------------------------------------
// Command execution & requester-only Share to Channel cache
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CachedShare {
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    report_text: String,
    shared: bool,
}

#[derive(Default)]
struct ShareCache {
    order: VecDeque<String>,
    entries: HashMap<String, CachedShare>,
}

enum ShareClaim {
    Missing,
    Forbidden,
    AlreadyShared,
    Claimed {
        target_message: MessageId,
        report_text: String,
    },
}

impl ShareCache {
    fn insert(&mut self, entry: CachedShare, limit: usize) -> String {
        while self.order.len() >= limit {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        let token = loop {
            let candidate = format!("{:016x}", fastrand::u64(..));
            if !self.entries.contains_key(&candidate) {
                break candidate;
            }
        };
        self.order.push_back(token.clone());
        self.entries.insert(token.clone(), entry);
        token
    }

    fn claim(&mut self, token: &str, user_id: UserId, channel_id: ChannelId) -> ShareClaim {
        let Some(entry) = self.entries.get_mut(token) else {
            return ShareClaim::Missing;
        };
        if entry.user_id != user_id || entry.channel_id != channel_id {
            return ShareClaim::Forbidden;
        }
        if entry.shared {
            return ShareClaim::AlreadyShared;
        }
        entry.shared = true;
        ShareClaim::Claimed {
            target_message: entry.target_message,
            report_text: entry.report_text.clone(),
        }
    }

    fn rollback(&mut self, token: &str) {
        if let Some(entry) = self.entries.get_mut(token) {
            entry.shared = false;
        }
    }
}

static SHARES: LazyLock<Mutex<ShareCache>> = LazyLock::new(Default::default);

fn cache_share(
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    report_text: String,
) -> String {
    let mut cache = SHARES.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(
        CachedShare {
            user_id,
            channel_id,
            target_message,
            report_text,
            shared: false,
        },
        MAX_SHARE_CACHE,
    )
}

fn rollback_share(token: &str) {
    let mut cache = SHARES.lock().unwrap_or_else(|e| e.into_inner());
    cache.rollback(token);
}

fn share_buttons(token: &str, shared: bool) -> Vec<Component> {
    let btn = if shared {
        button(
            format!("ai_detect:{SHARE_ACTION_PREFIX}{token}"),
            "Shared in Channel",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("✅"))
        .disabled(true)
    } else {
        button(
            format!("ai_detect:{SHARE_ACTION_PREFIX}{token}"),
            "Share to Channel",
            ButtonStyle::Primary,
        )
        .emoji(emoji("📢"))
    };
    vec![buttons([btn])]
}

async fn run(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let msg = ctx
        .target_message()
        .context("Detect AI used without a target message")?
        .clone();

    let cfg_settings = settings(&ctx.bot);
    let max_images = cfg_settings.max_images.max(1);
    let preview_targets = collect_images(&msg, max_images);
    if preview_targets.is_empty() {
        let empty_analysis = MessageAnalysis {
            results: Vec::new(),
            skipped_extra: 0,
            has_non_image_media: has_non_image_media(&msg),
        };
        let text = format_message_report(&empty_analysis);
        ctx.send(
            Draft::new()
                .content(text)
                .allowed_mentions(no_pings())
                .suppress_embeds(),
        )
        .await?;
        return Ok(());
    }

    // Downloads and external API checks take longer than Discord's 3-second window.
    ctx.defer().await?;

    let provider_cfg = ProviderConfig::from_env();
    let analysis = analyze_message(&ctx.bot.web, &provider_cfg, &msg, &cfg_settings).await;
    let report = format_message_report(&analysis);

    let mut draft = Draft::new()
        .content(report.clone())
        .allowed_mentions(no_pings())
        .suppress_embeds();
    if analysis.has_shareable_results() {
        let token = cache_share(ctx.author_id(), ctx.channel_id(), msg.id, report);
        draft = draft.components(share_buttons(&token, false));
    }

    ctx.send(draft).await?;
    Ok(())
}

async fn handle_share(ctx: &BotCtx, interaction: &ComponentInteraction, token: &str) -> Result<()> {
    let claim = {
        let mut cache = SHARES.lock().unwrap_or_else(|e| e.into_inner());
        cache.claim(token, interaction.user.id, interaction.channel_id)
    };
    let (target_message, report_text) = match claim {
        ShareClaim::Missing => {
            return Err(user_error(
                "That AI check expired — run `Apps → Detect AI` on the message again.",
            ));
        }
        ShareClaim::Forbidden => {
            return Err(user_error(
                "Only the person who ran this AI check can share it.",
            ));
        }
        ShareClaim::AlreadyShared => {
            return Err(user_error("Already shared in this channel!"));
        }
        ShareClaim::Claimed {
            target_message,
            report_text,
        } => (target_message, report_text),
    };

    if let Err(err) = interaction.defer(ctx).await {
        rollback_share(token);
        return Err(err);
    }

    let public_body = format!("{report_text}\n-# Shared by <@{}>", interaction.user.id);
    let sent = Draft::new()
        .content(public_body)
        .reply_to(target_message)
        .allowed_mentions(no_pings())
        .suppress_embeds()
        .send(&ctx.http, interaction.channel_id)
        .await;

    // If the target message was deleted before Share was clicked, Discord rejects `reply_to`
    // with 400/404; fall back to posting cleanly in the channel without a reply reference.
    let final_send = match sent {
        Ok(msg) => Ok(msg),
        Err(err) if matches!(error_status(&err), Some(400 | 404)) => {
            let fallback_body = format!(
                "{report_text}\n-# Shared by <@{}> (original message was deleted)",
                interaction.user.id
            );
            Draft::new()
                .content(fallback_body)
                .allowed_mentions(no_pings())
                .suppress_embeds()
                .send(&ctx.http, interaction.channel_id)
                .await
        }
        Err(err) => Err(err),
    };

    if let Err(err) = final_send {
        warn!("couldn't share AI check to channel: {err:#}");
        rollback_share(token);
        let _ = interaction
            .create_followup(
                ctx,
                Draft::new()
                    .content(format!("⚠️ Couldn't share to channel: {err:#}"))
                    .ephemeral(),
            )
            .await;
        return Ok(());
    }

    interaction
        .edit_response(
            ctx,
            Draft::new()
                .content(report_text)
                .components(share_buttons(token, true))
                .allowed_mentions(no_pings())
                .suppress_embeds(),
        )
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::util::discord::test_message;

    #[test]
    fn collect_images_uses_raw_url_dedups_and_excludes_video_audio() {
        let msg = test_message(json!({
            "id": "100",
            "channel_id": "200",
            "attachments": [
                {
                    "id": "1",
                    "filename": "photo.png",
                    "size": 1234,
                    "url": "https://cdn.discordapp.com/attachments/200/1/photo.png?ex=abc",
                    "proxy_url": "https://media.discordapp.net/attachments/200/1/photo.png",
                    "content_type": "image/png",
                    "width": 512,
                    "height": 512
                },
                {
                    "id": "2",
                    "filename": "clip.mp4",
                    "size": 5000,
                    "url": "https://cdn.discordapp.com/attachments/200/2/clip.mp4",
                    "proxy_url": "https://media.discordapp.net/attachments/200/2/clip.mp4",
                    "content_type": "video/mp4",
                    "width": 1280,
                    "height": 720
                },
                {
                    "id": "3",
                    "filename": "mystery_clip.webm",
                    "size": 4000,
                    "url": "https://cdn.discordapp.com/attachments/200/3/mystery_clip.webm",
                    "proxy_url": "https://media.discordapp.net/attachments/200/3/mystery_clip.webm",
                    "width": 640,
                    "height": 480
                },
                {
                    "id": "4",
                    "filename": "no_ext_image",
                    "size": 2000,
                    "url": "https://cdn.discordapp.com/attachments/200/4/no_ext_image",
                    "proxy_url": "https://media.discordapp.net/attachments/200/4/no_ext_image",
                    "width": 256,
                    "height": 256
                }
            ],
            "embeds": [
                {
                    "type": "image",
                    "thumbnail": {
                        "url": "https://cdn.discordapp.com/attachments/200/1/photo.png?ex=different_query",
                        "proxy_url": "https://images-ext-1.discordapp.net/external/dup"
                    }
                },
                {
                    "type": "image",
                    "thumbnail": {
                        "url": "https://example.com/art.webp",
                        "proxy_url": "https://images-ext-1.discordapp.net/external/art"
                    }
                },
                {
                    "type": "rich",
                    "image": {
                        "url": "https://example.com/card.jpg",
                        "proxy_url": "https://images-ext-1.discordapp.net/external/card"
                    },
                    "thumbnail": {
                        "url": "https://example.com/should_ignore_non_image_thumb.png"
                    }
                }
            ]
        }));

        let found = collect_images(&msg, 4);
        assert_eq!(found.len(), 4);
        assert_eq!(
            found[0].url, "https://cdn.discordapp.com/attachments/200/1/photo.png?ex=abc",
            "must use raw attachment url, never proxy_url"
        );
        assert_eq!(found[0].content_type, "image/png");
        assert_eq!(found[1].filename, "no_ext_image");
        assert_eq!(found[2].url, "https://example.com/art.webp");
        assert_eq!(found[3].url, "https://example.com/card.jpg");

        let (capped, skipped) = collect_images_counted(&msg, 2);
        assert_eq!(capped.len(), 2);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn share_cache_fifo_atomic_claim_and_rollback() {
        let mut cache = ShareCache::default();
        let u1 = UserId::new(1);
        let u2 = UserId::new(2);
        let ch = ChannelId::new(10);
        let msg = MessageId::new(99);

        let t1 = cache.insert(
            CachedShare {
                user_id: u1,
                channel_id: ch,
                target_message: msg,
                report_text: "first".into(),
                shared: false,
            },
            2,
        );
        let t2 = cache.insert(
            CachedShare {
                user_id: u1,
                channel_id: ch,
                target_message: msg,
                report_text: "second".into(),
                shared: false,
            },
            2,
        );
        let t3 = cache.insert(
            CachedShare {
                user_id: u1,
                channel_id: ch,
                target_message: msg,
                report_text: "third".into(),
                shared: false,
            },
            2,
        );

        assert!(matches!(cache.claim(&t1, u1, ch), ShareClaim::Missing));
        assert!(matches!(cache.claim(&t2, u2, ch), ShareClaim::Forbidden));
        assert!(matches!(
            cache.claim(&t2, u1, ch),
            ShareClaim::Claimed { .. }
        ));
        assert!(matches!(
            cache.claim(&t2, u1, ch),
            ShareClaim::AlreadyShared
        ));

        cache.rollback(&t2);
        assert!(matches!(
            cache.claim(&t2, u1, ch),
            ShareClaim::Claimed { .. }
        ));
        assert!(matches!(
            cache.claim(&t3, u1, ch),
            ShareClaim::Claimed { .. }
        ));
    }

    #[test]
    fn format_reports_cover_all_verdicts_and_stay_within_budget() {
        // Non-image media fallback stays compact and omits SynthID / Verify AI text.
        let video_only = MessageAnalysis {
            results: Vec::new(),
            skipped_extra: 0,
            has_non_image_media: true,
        };
        let video_text = format_message_report(&video_only);
        assert!(video_text.contains("Only images are supported"));
        assert!(!video_text.contains("SynthID"));
        assert!(!video_text.contains("synthid.com"));
        assert!(!video_text.contains("Verify AI"));

        // Confirmed AI via metadata + Sightengine breakdown + unconfigured Verify AI (hidden!).
        let confirmed = ImageAnalysis {
            filename: "gen.png".into(),
            metadata: MetadataReport {
                verdict: ProvenanceVerdict::AiGenerated,
                generator: Some("Stable Diffusion".into()),
                has_c2pa: true,
                signals: vec!["PNG parameters chunk".into()],
            },
            sightengine: SightengineOutcome::Checked(SightengineReport {
                ai_generated: 0.96,
                confidence: Some(0.95),
                generators: vec![("Midjourney".into(), 0.89), ("Flux".into(), 0.06)],
            }),
            synthid: SynthIdOutcome::Unavailable,
        };
        let txt = format_image_report(&confirmed);
        assert!(txt.contains("🤖 Confirmed AI"));
        assert!(txt.contains("C2PA present"));
        assert!(txt.contains("Stable Diffusion"));
        assert!(txt.contains("96% AI-generated (Midjourney 89%, Flux 6%)"));
        assert!(!txt.contains("SynthID"));
        assert!(!txt.contains("synthid.com"));
        assert!(!txt.contains("Verify AI"));
        assert!(txt.chars().count() <= REPORT_CHAR_BUDGET);

        // When Verify AI is configured and Checked, it renders cleanly and factors into verdicts.
        let verify_checked = ImageAnalysis {
            filename: "gemini.png".into(),
            metadata: MetadataReport {
                verdict: ProvenanceVerdict::None,
                generator: None,
                has_c2pa: false,
                signals: Vec::new(),
            },
            sightengine: SightengineOutcome::NotConfigured,
            synthid: SynthIdOutcome::Checked(SynthIdReport {
                detected: Some(true),
                label: "Very high AI likelihood".into(),
                c2pa_present: Some(true),
                c2pa_genai: true,
                c2pa_summary: Some("C2PA valid (Google LLC, fully GenAI)".into()),
            }),
        };
        assert_eq!(verdict_label(&verify_checked), "🤖 Confirmed AI");
        let verify_txt = format_image_report(&verify_checked);
        assert!(verify_txt.contains(
            "• **Verify AI (SynthID):** Very high AI likelihood · C2PA valid (Google LLC, fully GenAI)"
        ));
        assert!(!verify_txt.contains("synthid.com"));

        let verify_high_no_c2pa = ImageAnalysis {
            filename: "maybe_ai.png".into(),
            metadata: MetadataReport {
                verdict: ProvenanceVerdict::None,
                generator: None,
                has_c2pa: false,
                signals: Vec::new(),
            },
            sightengine: SightengineOutcome::NotConfigured,
            synthid: SynthIdOutcome::Checked(SynthIdReport {
                detected: Some(true),
                label: "High AI likelihood".into(),
                c2pa_present: Some(false),
                c2pa_genai: false,
                c2pa_summary: None,
            }),
        };
        assert_eq!(
            verdict_label(&verify_high_no_c2pa),
            "🤖 Likely AI (Verify AI)"
        );

        // Likely AI / Inconclusive / Likely real / Metadata check only.
        let make_se = |score: f64| ImageAnalysis {
            filename: "pic.jpg".into(),
            metadata: MetadataReport {
                verdict: ProvenanceVerdict::None,
                generator: None,
                has_c2pa: false,
                signals: Vec::new(),
            },
            sightengine: SightengineOutcome::Checked(SightengineReport {
                ai_generated: score,
                confidence: None,
                generators: Vec::new(),
            }),
            synthid: SynthIdOutcome::Unavailable,
        };
        assert_eq!(verdict_label(&make_se(0.96)), "🤖 Likely AI (96%)");
        assert_eq!(verdict_label(&make_se(0.52)), "❔ Inconclusive (52%)");
        assert_eq!(verdict_label(&make_se(0.04)), "✅ Likely real (4%)");

        let meta_only = ImageAnalysis {
            filename: "plain.png".into(),
            metadata: MetadataReport {
                verdict: ProvenanceVerdict::None,
                generator: None,
                has_c2pa: false,
                signals: Vec::new(),
            },
            sightengine: SightengineOutcome::NotConfigured,
            synthid: SynthIdOutcome::Unavailable,
        };
        assert_eq!(verdict_label(&meta_only), "🔍 Metadata check only");
        let meta_only_text = format_image_report(&meta_only);
        assert!(meta_only_text.contains("None found (absent or stripped)"));
        assert!(meta_only_text.contains("SIGHTENGINE_API_USER"));
        assert!(!meta_only_text.contains("SynthID"));
        assert!(!meta_only_text.contains("Verify AI"));

        // Multi-image report with unconfigured Verify AI also omits SynthID / Verify AI completely.
        let multi_unconfigured = format_message_report(&MessageAnalysis {
            results: vec![
                ImageCheckResult::Analyzed(make_se(0.90)),
                ImageCheckResult::Analyzed(make_se(0.10)),
            ],
            skipped_extra: 0,
            has_non_image_media: false,
        });
        assert!(!multi_unconfigured.contains("SynthID"));
        assert!(!multi_unconfigured.contains("Verify AI"));
        assert!(!multi_unconfigured.contains("synthid.com"));

        // Worst-case 4 verbose images still stay strictly <= REPORT_CHAR_BUDGET.
        let verbose_results = (0..4)
            .map(|i| {
                ImageCheckResult::Analyzed(ImageAnalysis {
                    filename: format!("very_long_filename_{i}_{}.png", "x".repeat(80)),
                    metadata: MetadataReport {
                        verdict: ProvenanceVerdict::AiGenerated,
                        generator: Some("A".repeat(120)),
                        has_c2pa: true,
                        signals: vec!["S".repeat(150), "T".repeat(150), "U".repeat(150)],
                    },
                    sightengine: SightengineOutcome::Error("E".repeat(200)),
                    synthid: SynthIdOutcome::Error("V".repeat(200)),
                })
            })
            .collect();
        let long_report = format_message_report(&MessageAnalysis {
            results: verbose_results,
            skipped_extra: 3,
            has_non_image_media: false,
        });
        assert!(
            long_report.chars().count() <= REPORT_CHAR_BUDGET,
            "report len {} exceeded budget {REPORT_CHAR_BUDGET}",
            long_report.chars().count()
        );
    }
}
