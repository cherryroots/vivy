//! ElevenLabs text to speech: one request turns her script into audio.
//! <https://elevenlabs.io/docs/api-reference/text-to-speech/convert>

use std::time::Duration;

use anyhow::bail;
use serde_json::json;

use super::Settings;
use crate::util::shorten;

const API: &str = "https://api.elevenlabs.io/v1/text-to-speech";
/// How long one request may take. A short voice message takes a few seconds.
const TIMEOUT: Duration = Duration::from_secs(90);

/// Audio encoding requested from ElevenLabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Opus at 48 kHz, closest to what Discord voice messages play (`audio.rs` turns it into OGG).
    Opus,
    /// Native MP3 at 44.1 kHz 128 kbps, ready for `/workspace`, ffmpeg mixing, web pages, or file attachments.
    Mp3,
}

impl OutputFormat {
    fn as_query(self) -> &'static str {
        match self {
            OutputFormat::Opus => "opus_48000_128",
            OutputFormat::Mp3 => "mp3_44100_128",
        }
    }
}

/// Speaks `text` (audio tags included) in the voice `voice_id`, with the model and voice
/// settings from `settings`. Returns the audio bytes in `format`.
pub async fn speak(
    web: &reqwest::Client,
    key: &str,
    settings: &Settings,
    voice_id: &str,
    text: &str,
    format: OutputFormat,
) -> anyhow::Result<Vec<u8>> {
    let mut body = json!({
        "text": text,
        "model_id": settings.model,
        "voice_settings": {
            "stability": settings.stability,
            "similarity_boost": settings.similarity,
        },
    });
    if let Some(language) = &settings.language {
        body["language_code"] = language.clone().into();
    }
    let response = web
        .post(format!("{API}/{voice_id}"))
        .query(&[("output_format", format.as_query())])
        .header("xi-api-key", key)
        // The client has no overall timeout, and a stuck request would hold up the answer.
        .timeout(TIMEOUT)
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        bail!(
            "ElevenLabs answered {status}: {}",
            shorten(text.trim(), 300)
        );
    }
    Ok(response.bytes().await?.to_vec())
}
