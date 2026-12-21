//! Generating and editing music with Google's Lyria 4 through the Interactions API.
//!
//! Each generation or edit turn is `POST /v1beta/interactions` with `Api-Revision: 2026-05-20`.
//! Lyria 4 stores interactions (`store: true`, retained 55 days on paid keys), so multi-turn
//! editing (inpainting, outpainting, stem edits, lyric changes, genre swaps) chains turns with
//! `previous_interaction_id`. Instrumental WAV/MP3 references go inline as base64 up to
//! [`MAX_INLINE_AUDIO_BYTES`] (keeping 55-day chain retention) or via the Gemini Files API
//! when larger (48-hour chain window).
//!
//! Pricing: Lyria 4 is billed at a flat $0.10 per successful request (Lyria 3.5 is $0.08;
//! blocked requests return no audio and are not billed). Each successful track's cost is
//! added to Gemini's [`Spend`] under the request's job ("music").
//!
//! Docs: <https://aistudio.google.com/docs/music-generation>

use std::time::Duration;

use anyhow::Context as _;
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Value, json};

use super::files::Files;
use super::{BASE_URL, MAX_INLINE_AUDIO_BYTES};
use crate::ai::api::{self, error_message};
use crate::ai::spend::{Spend, Used};
use crate::core::user_error;

/// Interactions API revision required by Lyria 4.
const API_REVISION: &str = "2026-05-20";
/// Waits before retrying when Google's API is busy or rate limited.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(15)];
/// Flat USD price per successful Lyria 4 generation or edit request (paid tier).
pub const LYRIA_4_PRICE_USD: f64 = 0.10;
/// Flat USD price per successful Lyria 3.5 request.
pub const LYRIA_3_5_PRICE_USD: f64 = 0.08;

/// An instrumental WAV or MP3 clip passed as style reference or direct arrangement base.
#[derive(Debug, Clone)]
pub struct AudioReference<'a> {
    pub name: &'a str,
    /// `"audio/mpeg"` or `"audio/wav"`.
    pub mime_type: &'a str,
    pub data: &'a [u8],
}

/// One song generation or multi-turn edit request.
#[derive(Debug, Clone)]
pub struct MusicRequest<'a> {
    /// Model ID, e.g. `"lyria-4"`.
    pub model: &'a str,
    pub prompt: &'a str,
    /// Prior Lyria 4 interaction ID for multi-turn editing, inpainting, outpainting, or stems.
    pub previous_interaction_id: Option<&'a str>,
    /// Optional purely instrumental WAV or MP3 reference clip.
    pub audio_reference: Option<AudioReference<'a>>,
    /// Requested audio format: `"mp3"` (default, 48 kHz 192 kbps) or `"wav"` (48 kHz 16-bit PCM).
    pub format: &'a str,
    /// Spend job name under Gemini's spend tracker (typically `"music"`).
    pub job: &'static str,
}

/// A finished track returned by Lyria.
#[derive(Debug, Clone, PartialEq)]
pub struct MusicTrack {
    /// Interaction ID for chaining follow-up edits via `previous_interaction_id`.
    pub interaction_id: String,
    pub data: Vec<u8>,
    pub mime_type: String,
    /// File extension: `"mp3"` or `"wav"`.
    pub format: String,
    /// Generated lyrics and timestamped song structure (Song Plan), if present.
    pub lyrics: Option<String>,
    /// True when an audio reference exceeded inline size and went through the Gemini Files API
    /// (follow-up `previous_interaction_id` edits on that chain expire after 48 hours instead of 55 days).
    pub used_files_api: bool,
    /// Estimated cost in USD.
    pub usd: f64,
}

/// Client for Google's Lyria music generation via the Gemini Interactions API.
#[derive(Clone)]
pub struct Music {
    http: reqwest::Client,
    key: String,
    base_url: String,
    files: Files,
    /// Gemini's spend tracker, where each successful track's cost is added; `None` in tests.
    spend: Option<Spend>,
}

/// Payloads above this threshold offload base64 encode/decode via `spawn_blocking`.
const ASYNC_BASE64_THRESHOLD: usize = 64 * 1024;

impl Music {
    pub fn new(http: reqwest::Client, key: String, spend: Option<Spend>) -> Music {
        Music {
            files: Files::new(http.clone(), key.clone()),
            http,
            key,
            base_url: BASE_URL.to_string(),
            spend,
        }
    }

    /// Overrides the Gemini API base URL (for mock-HTTP integration tests).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    /// Generates or edits one song. Full-length Lyria 4 generations can take up to a few minutes.
    pub async fn generate(&self, req: &MusicRequest<'_>) -> anyhow::Result<MusicTrack> {
        let (audio_part, used_files_api) = match &req.audio_reference {
            Some(audio) => {
                let (part, uploaded) = self.prepare_audio_part(audio).await?;
                (Some(part), uploaded)
            }
            None => (None, false),
        };
        let body = request_body(req, audio_part);
        let answer = self
            .post(&body, req.previous_interaction_id.is_some())
            .await?;
        let mut track = read_answer(&answer, req.model, req.format).await?;
        track.used_files_api = used_files_api;
        if let Some(spend) = &self.spend {
            spend
                .add(
                    req.job,
                    Used {
                        usd: track.usd,
                        ..Used::default()
                    },
                )
                .await;
        }
        Ok(track)
    }

    /// Encodes a small audio reference inline (preserving 55-day multi-turn chain retention),
    /// or uploads a large clip via the Gemini Files API (returns `true` for `used_files_api`).
    async fn prepare_audio_part(
        &self,
        audio: &AudioReference<'_>,
    ) -> anyhow::Result<(Value, bool)> {
        if audio.data.len() <= MAX_INLINE_AUDIO_BYTES {
            let encoded = if audio.data.len() > ASYNC_BASE64_THRESHOLD {
                let bytes = audio.data.to_vec();
                tokio::task::spawn_blocking(move || BASE64_STANDARD.encode(&bytes))
                    .await
                    .context("encoding reference audio base64 failed")?
            } else {
                BASE64_STANDARD.encode(audio.data)
            };
            Ok((inline_audio_part_encoded(audio.mime_type, encoded), false))
        } else {
            let uri = self
                .files
                .upload(audio.name, audio.mime_type, audio.data)
                .await
                .context("uploading reference audio to Gemini")?;
            Ok((uri_audio_part(audio.mime_type, &uri), true))
        }
    }

    /// Posts an interaction to `/v1beta/interactions`, retrying transient server/rate errors.
    async fn post(&self, body: &Value, has_previous: bool) -> anyhow::Result<Value> {
        let request = || {
            self.http
                .post(format!("{}/v1beta/interactions", self.base_url))
                .header("x-goog-api-key", &self.key)
                .header("Api-Revision", API_REVISION)
                .json(body)
        };
        let busy = [429, 500, 502, 503, 504];
        let response = api::send_retrying("Google Lyria", request, &busy, &RETRY_WAITS)
            .await
            .context("couldn't reach Google Lyria")?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.context("Lyria sent invalid JSON");
        }
        let text = response.text().await.unwrap_or_default();
        Err(map_http_error(status, &text, has_previous))
    }
}

fn inline_audio_part_encoded(mime_type: &str, encoded: String) -> Value {
    json!({
        "type": "audio",
        "mime_type": mime_type,
        "data": encoded,
    })
}

#[cfg(test)]
fn inline_audio_part(mime_type: &str, data: &[u8]) -> Value {
    inline_audio_part_encoded(mime_type, BASE64_STANDARD.encode(data))
}

fn uri_audio_part(mime_type: &str, uri: &str) -> Value {
    json!({
        "type": "audio",
        "mime_type": mime_type,
        "uri": uri,
    })
}

/// Builds the Interactions API JSON request body for Lyria.
fn request_body(req: &MusicRequest<'_>, audio_part: Option<Value>) -> Value {
    let input = match audio_part {
        Some(part) => json!([
            {"type": "text", "text": req.prompt},
            part,
        ]),
        None => json!(req.prompt),
    };
    let mut body = json!({
        "model": req.model,
        "input": input,
        "store": true,
    });
    if let Some(prev) = req.previous_interaction_id {
        body["previous_interaction_id"] = json!(prev);
    }
    if req.format.trim().eq_ignore_ascii_case("wav") {
        body["response_format"] = json!({
            "type": "audio",
            "mime_type": "audio/wav",
        });
    }
    body
}

/// Flat estimated price in USD for one successful request.
fn price_for(model: &str) -> f64 {
    if model.starts_with("lyria-3.5") {
        LYRIA_3_5_PRICE_USD
    } else {
        LYRIA_4_PRICE_USD
    }
}

/// Extracts the generated audio, lyrics/song plan, and interaction ID from a Lyria response.
async fn read_answer(
    answer: &Value,
    model: &str,
    asked_format: &str,
) -> anyhow::Result<MusicTrack> {
    if answer["status"].as_str() == Some("failed") {
        let code = answer["errors"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|e| e["code"].as_str());
        let msg = answer["errors"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|e| e["message"].as_str())
            .unwrap_or("music generation failed");
        return Err(blocked_or_bad_request(code, msg));
    }

    let interaction_id = answer["id"].as_str().unwrap_or_default().to_string();
    let mut audio_data: Option<(&str, Option<&str>)> = None;
    let mut lyrics_parts: Vec<&str> = Vec::new();

    if let Some(steps) = answer["steps"].as_array() {
        for step in steps {
            if step["type"].as_str() != Some("model_output") {
                continue;
            }
            if let Some(content) = step["content"].as_array() {
                for item in content {
                    match item["type"].as_str() {
                        Some("audio") => {
                            if let Some(b64) = item["data"].as_str() {
                                audio_data = Some((b64, item["mime_type"].as_str()));
                            }
                        }
                        Some("text") => {
                            if let Some(text) = item["text"].as_str().map(str::trim)
                                && !text.is_empty()
                            {
                                lyrics_parts.push(text);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let (encoded, mime) = audio_data.context("Lyria's answer has no audio")?;
    let data = if encoded.len() > ASYNC_BASE64_THRESHOLD {
        let encoded_owned = encoded.to_string();
        tokio::task::spawn_blocking(move || BASE64_STANDARD.decode(&encoded_owned))
            .await
            .context("decoding Lyria's audio task failed")?
            .context("Lyria's audio isn't valid base64")?
    } else {
        BASE64_STANDARD
            .decode(encoded)
            .context("Lyria's audio isn't valid base64")?
    };
    let mime_type = mime
        .unwrap_or(if asked_format.eq_ignore_ascii_case("wav") {
            "audio/wav"
        } else {
            "audio/mpeg"
        })
        .to_string();
    let format = if mime_type.contains("wav") {
        "wav"
    } else {
        "mp3"
    }
    .to_string();
    let lyrics = if lyrics_parts.is_empty() {
        None
    } else {
        Some(lyrics_parts.join("\n\n"))
    };

    Ok(MusicTrack {
        interaction_id,
        data,
        mime_type,
        format,
        lyrics,
        used_files_api: false,
        usd: price_for(model),
    })
}

/// Maps HTTP errors from Lyria into actionable user errors (for 400/404) or internal errors.
fn map_http_error(status: reqwest::StatusCode, text: &str, has_previous: bool) -> anyhow::Error {
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    let code = parsed.as_ref().and_then(|v| {
        v["error"]["code"]
            .as_str()
            .or_else(|| v["error"]["status"].as_str())
            .or_else(|| v["code"].as_str())
    });
    let message = error_message(text);

    if has_previous {
        let lower = message.to_ascii_lowercase();
        if status == reqwest::StatusCode::NOT_FOUND
            || (status == reqwest::StatusCode::BAD_REQUEST
                && (lower.contains("expired")
                    || lower.contains("not found")
                    || lower.contains("previous_interaction_id")))
        {
            return user_error(
                "that previous track ID wasn't found or has expired (Lyria keeps tracks for 55 days, or 48 hours when built from a >10 MB uploaded audio reference). Generate a fresh track instead.",
            );
        }
    }
    if status == reqwest::StatusCode::BAD_REQUEST {
        return blocked_or_bad_request(code, &message);
    }
    anyhow::anyhow!("Lyria answered {status}: {message}")
}

fn blocked_or_bad_request(code: Option<&str>, message: &str) -> anyhow::Error {
    match code {
        Some("prohibited_content") => user_error(format!(
            "Lyria blocked this request (prohibited_content): {message}. Note: uploaded audio references must be purely instrumental (no singing, speech, or humming), and prompts must describe a musical style rather than imitating a specific real artist or voice."
        )),
        Some("recitation") => user_error(format!(
            "Lyria blocked this request (recitation): {message}. Write original lyrics rather than existing copyrighted lyrics."
        )),
        Some(block @ ("safety" | "blocklist" | "content_blocked")) => user_error(format!(
            "Lyria blocked this request ({block}): {message}. Rephrase the prompt (describe style/era, not real artists) and try again."
        )),
        _ => user_error(format!("Lyria couldn't generate that: {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::errors::is_user_error;

    fn sample_request<'a>() -> MusicRequest<'a> {
        MusicRequest {
            model: "lyria-4",
            prompt: "A 90-second upbeat indie-pop song",
            previous_interaction_id: None,
            audio_reference: None,
            format: "mp3",
            job: "music",
        }
    }

    #[test]
    fn text_request_defaults_to_mp3_without_response_format() {
        let req = sample_request();
        let body = request_body(&req, None);
        assert_eq!(body["model"], "lyria-4");
        assert_eq!(body["input"], "A 90-second upbeat indie-pop song");
        assert_eq!(body["store"], true);
        assert!(body.get("response_format").is_none());
        assert!(body.get("previous_interaction_id").is_none());
    }

    #[test]
    fn wav_and_previous_interaction_id_are_encoded() {
        let mut req = sample_request();
        req.format = "wav";
        req.previous_interaction_id = Some("int_abc123");
        let body = request_body(&req, None);
        assert_eq!(body["previous_interaction_id"], "int_abc123");
        assert_eq!(
            body["response_format"],
            json!({"type": "audio", "mime_type": "audio/wav"})
        );
    }

    #[test]
    fn audio_reference_builds_multimodal_input_array() {
        let req = sample_request();
        let inline = inline_audio_part("audio/mpeg", &[1, 2, 3]);
        let body = request_body(&req, Some(inline));
        assert_eq!(
            body["input"],
            json!([
                {"type": "text", "text": "A 90-second upbeat indie-pop song"},
                {"type": "audio", "mime_type": "audio/mpeg", "data": "AQID"}
            ])
        );

        let uploaded = uri_audio_part(
            "audio/wav",
            "https://generativelanguage.googleapis.com/v1beta/files/xyz",
        );
        let body = request_body(&req, Some(uploaded));
        assert_eq!(
            body["input"][1],
            json!({
                "type": "audio",
                "mime_type": "audio/wav",
                "uri": "https://generativelanguage.googleapis.com/v1beta/files/xyz"
            })
        );
    }

    #[tokio::test]
    async fn reads_interleaved_lyrics_and_audio_steps() {
        let answer = json!({
            "id": "int_track_42",
            "steps": [
                {"type": "user_input", "content": [{"type": "text", "text": "prompt"}]},
                {
                    "type": "model_output",
                    "content": [
                        {"type": "text", "text": "[Verse 1]\nNeon lights"},
                        {"type": "audio", "mime_type": "audio/mpeg", "data": "AQI="}
                    ]
                },
                {
                    "type": "model_output",
                    "content": [
                        {"type": "text", "text": "[Chorus]\nDrive all night"}
                    ]
                }
            ]
        });
        let track = read_answer(&answer, "lyria-4", "mp3").await.unwrap();
        assert_eq!(track.interaction_id, "int_track_42");
        assert_eq!(track.data, vec![1, 2]);
        assert_eq!(track.mime_type, "audio/mpeg");
        assert_eq!(track.format, "mp3");
        assert_eq!(
            track.lyrics.as_deref(),
            Some("[Verse 1]\nNeon lights\n\n[Chorus]\nDrive all night")
        );
        assert_eq!(track.usd, LYRIA_4_PRICE_USD);
        assert!(!track.used_files_api);
    }

    #[test]
    fn prices_lyria_4_and_lyria_3_5_distinctly() {
        assert_eq!(price_for("lyria-4"), LYRIA_4_PRICE_USD);
        assert_eq!(price_for("lyria-3.5"), LYRIA_3_5_PRICE_USD);
    }

    #[tokio::test]
    async fn reads_wav_mime_type() {
        let answer = json!({
            "id": "int_wav_1",
            "steps": [{
                "type": "model_output",
                "content": [
                    {"type": "audio", "mime_type": "audio/wav", "data": "UklGRg=="}
                ]
            }]
        });
        let track = read_answer(&answer, "lyria-4", "wav").await.unwrap();
        assert_eq!(track.format, "wav");
        assert_eq!(track.mime_type, "audio/wav");
        assert!(track.lyrics.is_none());
    }

    #[test]
    fn maps_lyria_block_codes_and_expired_previous_id_to_user_errors() {
        let err = map_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"prohibited_content","message":"vocal detected"}}"#,
            false,
        );
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("purely instrumental"));

        let err = map_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"recitation","message":"copyrighted lyrics"}}"#,
            false,
        );
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("original lyrics"));

        let err = map_http_error(
            reqwest::StatusCode::NOT_FOUND,
            r#"{"error":{"message":"not found"}}"#,
            true,
        );
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("55 days"));

        let err = map_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"Referenced file has expired"}}"#,
            true,
        );
        assert!(is_user_error(&err));
        assert!(err.to_string().contains("48 hours"));

        let err = map_http_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"message":"boom"}}"#,
            false,
        );
        assert!(!is_user_error(&err));
    }
}
