//! External AI-image detection provider clients:
//! - Sightengine `genai` API (pixel classifier + generator breakdown)
//! - Optional Google Cloud Vertex AI Verify AI (`ai-content-detection:detectContent`)
//!
//! Both providers are optional: missing credentials return `NotConfigured` / `Unavailable`
//! cleanly instead of failing. Error messages always scrub API credentials and bearer tokens.

use std::collections::HashMap;
use std::time::Duration;

use base64::Engine as _;
use reqwest::StatusCode;
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use crate::util::http::read_bounded;
use crate::util::{env_key, shorten};

const DEFAULT_SIGHTENGINE_BASE: &str = "https://api.sightengine.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
/// Maximum raw image size accepted by Google Cloud Vertex AI Verify AI (20 MiB).
const MAX_SYNTHID_BYTES: usize = 20 * 1024 * 1024;
/// Upper bound on JSON response bodies read from external detection APIs (512 KiB).
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// Minimum generator breakdown probability reported in [`SightengineReport::generators`].
const MIN_GENERATOR_SCORE: f64 = 0.05;
/// Maximum number of generator breakdown entries kept in [`SightengineReport::generators`].
const MAX_GENERATORS: usize = 5;

/// Credentials and endpoints for external AI-image detection providers.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub sightengine_user: Option<String>,
    pub sightengine_secret: Option<String>,
    pub sightengine_base: String,
    pub vertex_verify_project: Option<String>,
    pub vertex_verify_url: Option<String>,
    pub vertex_verify_token: Option<String>,
}

impl ProviderConfig {
    /// Reads provider settings from environment variables.
    pub fn from_env() -> Self {
        let sightengine_base = env_key("SIGHTENGINE_BASE")
            .map(|base| base.trim_end_matches('/').to_string())
            .filter(|base| !base.is_empty())
            .unwrap_or_else(|| DEFAULT_SIGHTENGINE_BASE.to_string());

        Self {
            sightengine_user: env_key("SIGHTENGINE_API_USER"),
            sightengine_secret: env_key("SIGHTENGINE_API_SECRET"),
            sightengine_base,
            vertex_verify_project: env_key("VERTEX_VERIFY_AI_PROJECT"),
            vertex_verify_url: env_key("VERTEX_VERIFY_AI_URL"),
            vertex_verify_token: env_key("VERTEX_VERIFY_AI_TOKEN"),
        }
    }

    /// Returns `true` when Sightengine credentials and base URL are configured.
    pub fn has_sightengine(&self) -> bool {
        non_empty(&self.sightengine_user).is_some()
            && non_empty(&self.sightengine_secret).is_some()
            && !self
                .sightengine_base
                .trim()
                .trim_end_matches('/')
                .is_empty()
    }

    /// Resolves the Vertex AI Verify AI `:detectContent` endpoint URL, preferring an explicit
    /// `VERTEX_VERIFY_AI_URL` override and otherwise building the standard Vertex AI endpoint
    /// from `VERTEX_VERIFY_AI_PROJECT`.
    pub fn vertex_verify_endpoint(&self) -> Option<String> {
        if let Some(url) = non_empty(&self.vertex_verify_url) {
            return Some(url.to_string());
        }
        let project = non_empty(&self.vertex_verify_project)?;
        Some(format!(
            "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/publishers/google/models/ai-content-detection:detectContent"
        ))
    }

    /// Returns `true` when both a Vertex AI Verify AI endpoint (via project or URL) and bearer
    /// token are configured.
    pub fn has_synthid(&self) -> bool {
        self.vertex_verify_endpoint().is_some() && non_empty(&self.vertex_verify_token).is_some()
    }
}

/// Parsed result from Sightengine's `genai` image classifier.
#[derive(Debug, Clone, PartialEq)]
pub struct SightengineReport {
    pub ai_generated: f64,
    pub confidence: Option<f64>,
    pub generators: Vec<(String, f64)>,
}

/// Outcome of calling Sightengine's `genai` detector.
#[derive(Debug, Clone, PartialEq)]
pub enum SightengineOutcome {
    NotConfigured,
    Checked(SightengineReport),
    Error(String),
}

/// Parsed result from Google Cloud Vertex AI Verify AI (`ai-content-detection:detectContent`).
#[derive(Debug, Clone, PartialEq)]
pub struct SynthIdReport {
    pub detected: Option<bool>,
    pub label: String,
    pub c2pa_present: Option<bool>,
    pub c2pa_genai: bool,
    pub c2pa_summary: Option<String>,
}

/// Outcome of calling Google Cloud Vertex AI Verify AI / SynthID.
#[derive(Debug, Clone, PartialEq)]
pub enum SynthIdOutcome {
    Unavailable,
    Checked(SynthIdReport),
    Error(String),
}

/// Checks an image against Sightengine's `genai` model.
pub async fn check_sightengine(
    client: &reqwest::Client,
    cfg: &ProviderConfig,
    bytes: &[u8],
    filename: &str,
    content_type: &str,
) -> SightengineOutcome {
    if !cfg.has_sightengine() {
        return SightengineOutcome::NotConfigured;
    }

    let Some(api_user) = non_empty(&cfg.sightengine_user) else {
        return SightengineOutcome::NotConfigured;
    };
    let Some(api_secret) = non_empty(&cfg.sightengine_secret) else {
        return SightengineOutcome::NotConfigured;
    };
    let base = cfg.sightengine_base.trim().trim_end_matches('/');
    let secrets = [api_user, api_secret];

    let safe_name = safe_filename(filename, content_type);
    let mime = clean_mime(content_type);
    let media_part = if mime.is_empty() {
        Part::bytes(bytes.to_vec()).file_name(safe_name)
    } else {
        match Part::bytes(bytes.to_vec())
            .file_name(safe_name.clone())
            .mime_str(mime)
        {
            Ok(part) => part,
            Err(_) => Part::bytes(bytes.to_vec()).file_name(safe_name),
        }
    };

    let form = Form::new()
        .text("models", "genai")
        .text("api_user", api_user.to_string())
        .text("api_secret", api_secret.to_string())
        .part("media", media_part);

    let url = format!("{base}/1.0/check.json");
    let response = match client
        .post(&url)
        .timeout(REQUEST_TIMEOUT)
        .multipart(form)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return SightengineOutcome::Error(transport_error("Sightengine", &err, &secrets));
        }
    };

    let status = response.status();
    let body = match read_bounded(response, MAX_RESPONSE_BYTES).await {
        Ok(data) => data,
        Err(_) => {
            return SightengineOutcome::Error("failed to read Sightengine response".to_string());
        }
    };

    if !status.is_success() {
        return SightengineOutcome::Error(sightengine_http_error(status, &body, &secrets));
    }

    let json: Value = match serde_json::from_slice(&body) {
        Ok(val) => val,
        Err(_) => {
            return SightengineOutcome::Error("Sightengine returned invalid JSON".to_string());
        }
    };

    match parse_sightengine_response(&json) {
        Ok(report) => SightengineOutcome::Checked(report),
        Err(msg) => SightengineOutcome::Error(clean_error_text(&msg, &secrets)),
    }
}

/// Checks an image against Google Cloud Vertex AI Verify AI (`ai-content-detection:detectContent`).
pub async fn check_synthid(
    client: &reqwest::Client,
    cfg: &ProviderConfig,
    bytes: &[u8],
    content_type: &str,
) -> SynthIdOutcome {
    let Some(url) = cfg.vertex_verify_endpoint() else {
        return SynthIdOutcome::Unavailable;
    };
    let Some(token) = non_empty(&cfg.vertex_verify_token) else {
        return SynthIdOutcome::Unavailable;
    };
    let secrets = [token];

    if bytes.len() > MAX_SYNTHID_BYTES {
        return SynthIdOutcome::Error(
            "image exceeds Vertex AI Verify AI's 20 MiB limit".to_string(),
        );
    }

    let Some(mime_type) = resolve_verify_ai_mime(content_type, bytes) else {
        return SynthIdOutcome::Error(
            "Unsupported format for Verify AI (JPEG/PNG/WebP only)".to_string(),
        );
    };

    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let payload = serde_json::json!({
        "content": {
            "parts": [
                {
                    "inlineData": {
                        "mimeType": mime_type,
                        "data": encoded,
                    }
                }
            ]
        }
    });

    let response = match client
        .post(&url)
        .timeout(REQUEST_TIMEOUT)
        .bearer_auth(token)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return SynthIdOutcome::Error(transport_error("Vertex AI Verify AI", &err, &secrets));
        }
    };

    let status = response.status();
    let body = match read_bounded(response, MAX_RESPONSE_BYTES).await {
        Ok(data) => data,
        Err(_) => {
            return SynthIdOutcome::Error(
                "failed to read Vertex AI Verify AI response".to_string(),
            );
        }
    };

    if !status.is_success() {
        return SynthIdOutcome::Error(synthid_http_error(status, &body, &secrets));
    }

    let json: Value = match serde_json::from_slice(&body) {
        Ok(val) => val,
        Err(_) => {
            return SynthIdOutcome::Error("Vertex AI Verify AI returned invalid JSON".to_string());
        }
    };

    match parse_synthid_response(&json) {
        Ok(report) => SynthIdOutcome::Checked(report),
        Err(msg) => SynthIdOutcome::Error(clean_error_text(&msg, &secrets)),
    }
}

fn resolve_verify_ai_mime(content_type: &str, bytes: &[u8]) -> Option<&'static str> {
    let cleaned = clean_mime(content_type).to_ascii_lowercase();
    match cleaned.as_str() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/webp" => Some("image/webp"),
        "" | "application/octet-stream" => sniff_verify_ai_mime(bytes),
        _ => None,
    }
}

fn sniff_verify_ai_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn clean_mime(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or("").trim()
}

fn safe_filename(filename: &str, content_type: &str) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\'')
        .take(128)
        .collect();
    if !cleaned.is_empty() {
        return cleaned;
    }
    let ext = match clean_mime(content_type).to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };
    format!("image.{ext}")
}

fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        let secret = secret.trim();
        if !secret.is_empty() {
            out = out.replace(secret, "[redacted]");
        }
    }
    out
}

fn clean_error_text(text: &str, secrets: &[&str]) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let scrubbed = redact_secrets(single_line.trim(), secrets);
    shorten(&scrubbed, 200)
}

fn transport_error(provider: &str, err: &reqwest::Error, secrets: &[&str]) -> String {
    if err.is_timeout() {
        format!("{provider} request timed out")
    } else if err.is_connect() {
        format!("could not reach {provider}")
    } else {
        // Drop URL details from reqwest errors so query parameters or credentials cannot leak.
        let detail = clean_error_text(&format!("{err}"), secrets);
        let detail = detail.split(" for url (").next().unwrap_or(&detail).trim();
        if detail.is_empty() {
            format!("{provider} request failed")
        } else {
            format!("{provider} request failed: {detail}")
        }
    }
}

fn sightengine_http_error(status: StatusCode, body: &[u8], secrets: &[&str]) -> String {
    let api_message = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        v.pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_string)
    });

    match status.as_u16() {
        401 | 403 => "Sightengine authentication failed (check API credentials)".to_string(),
        402 | 429 => "Sightengine rate limit or quota reached".to_string(),
        413 => "image is too large for Sightengine".to_string(),
        code if status.is_server_error() => format!("Sightengine service error (HTTP {code})"),
        code => match api_message {
            Some(msg) if !msg.trim().is_empty() => format!(
                "Sightengine error (HTTP {code}): {}",
                clean_error_text(&msg, secrets)
            ),
            _ => format!("Sightengine returned HTTP {code}"),
        },
    }
}

fn synthid_http_error(status: StatusCode, body: &[u8], secrets: &[&str]) -> String {
    let api_message = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        v.pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| v.get("message").and_then(Value::as_str))
            .map(str::to_string)
    });

    match status.as_u16() {
        401 | 403 => "Vertex AI Verify AI authentication or allowlist check failed".to_string(),
        429 => "Vertex AI Verify AI rate limit or quota reached".to_string(),
        413 => "image exceeds Vertex AI Verify AI size limit".to_string(),
        code if status.is_server_error() => {
            format!("Vertex AI Verify AI service error (HTTP {code})")
        }
        code => match api_message {
            Some(msg) if !msg.trim().is_empty() => format!(
                "Vertex AI Verify AI error (HTTP {code}): {}",
                clean_error_text(&msg, secrets)
            ),
            _ => format!("Vertex AI Verify AI returned HTTP {code}"),
        },
    }
}

/// Parses a Sightengine `/1.0/check.json` JSON payload.
fn parse_sightengine_response(value: &Value) -> Result<SightengineReport, String> {
    if let Some(status) = value.get("status").and_then(Value::as_str) {
        if status.eq_ignore_ascii_case("failure") {
            let err_type = value
                .pointer("/error/type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let err_msg = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if matches!(err_type.as_str(), "usage_limit" | "rate_limit")
                || err_msg.is_some_and(looks_like_quota_message)
            {
                return Err(match err_msg {
                    Some(msg) => format!("Sightengine quota/rate limit reached: {msg}"),
                    None => "Sightengine quota/rate limit reached".to_string(),
                });
            }
            if matches!(
                err_type.as_str(),
                "credentials_error" | "authentication_error"
            ) {
                return Err("Sightengine authentication failed (check API credentials)".to_string());
            }
            return Err(err_msg
                .map(str::to_string)
                .unwrap_or_else(|| "Sightengine reported an error".to_string()));
        }
        if !status.eq_ignore_ascii_case("success") {
            return Err(format!("unexpected Sightengine status: {status}"));
        }
    }

    let ai_generated = value
        .pointer("/type/ai_generated")
        .and_then(Value::as_f64)
        .or_else(|| value.pointer("/genai/ai_generated").and_then(Value::as_f64))
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0))
        .ok_or_else(|| "Sightengine response missing type.ai_generated score".to_string())?;

    let confidence = value
        .pointer("/genai/confidence")
        .and_then(Value::as_f64)
        .or_else(|| {
            value
                .pointer("/genai/robust_ai_generated")
                .and_then(Value::as_f64)
        })
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0));

    let generators = extract_sightengine_generators(value);

    Ok(SightengineReport {
        ai_generated,
        confidence,
        generators,
    })
}

fn looks_like_quota_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("too many requests")
        || lower.contains("limit reached")
}

fn extract_sightengine_generators(value: &Value) -> Vec<(String, f64)> {
    const IGNORED_GENAI_KEYS: &[&str] = &[
        "confidence",
        "robust_ai_generated",
        "ai_generated",
        "score",
        "version",
        "status",
        "details",
        "generators",
    ];

    let map = value
        .pointer("/genai/details")
        .and_then(Value::as_object)
        .or_else(|| {
            value
                .pointer("/genai/generators")
                .and_then(Value::as_object)
        })
        .or_else(|| {
            value
                .pointer("/type/ai_generated_details")
                .and_then(Value::as_object)
        })
        .or_else(|| value.pointer("/type/generators").and_then(Value::as_object))
        .or_else(|| value.get("generators").and_then(Value::as_object));

    let (entries, filter_metadata_keys) = match map {
        Some(obj) => (obj, false),
        None => match value.get("genai").and_then(Value::as_object) {
            Some(obj) => (obj, true),
            None => return Vec::new(),
        },
    };

    let mut deduped: HashMap<String, f64> = HashMap::new();
    for (key, raw_val) in entries {
        if filter_metadata_keys
            && IGNORED_GENAI_KEYS
                .iter()
                .any(|ignored| ignored.eq_ignore_ascii_case(key))
        {
            continue;
        }
        let score = raw_val.as_f64().or_else(|| {
            raw_val
                .get("score")
                .or_else(|| raw_val.get("probability"))
                .and_then(Value::as_f64)
        });
        let Some(score) = score.filter(|v| v.is_finite()) else {
            continue;
        };
        let clamped = score.clamp(0.0, 1.0);
        if clamped < MIN_GENERATOR_SCORE {
            continue;
        }
        let name = display_generator_name(key);
        deduped
            .entry(name)
            .and_modify(|existing| {
                if clamped > *existing {
                    *existing = clamped;
                }
            })
            .or_insert(clamped);
    }

    let mut generators: Vec<(String, f64)> = deduped.into_iter().collect();
    generators.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    generators.truncate(MAX_GENERATORS);
    generators
}

fn display_generator_name(key: &str) -> String {
    let normalized: String = key
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            '-' | ' ' => '_',
            _ => c,
        })
        .collect();

    match normalized.as_str() {
        "midjourney" | "mj" => "Midjourney".to_string(),
        "flux" | "flux_1" | "flux_pro" | "flux_dev" | "flux_schnell" => "Flux".to_string(),
        "stable_diffusion" | "stablediffusion" | "sd" | "sdxl" => "Stable Diffusion".to_string(),
        "dalle" | "dall_e" | "dalle2" | "dall_e_2" | "dalle3" | "dall_e_3" => "DALL-E".to_string(),
        "firefly" | "adobe_firefly" => "Adobe Firefly".to_string(),
        "ideogram" => "Ideogram".to_string(),
        "imagen" | "google_imagen" | "imagen3" | "imagen_3" => "Google Imagen".to_string(),
        "gpt" | "gpt_image" | "gpt_4o" | "gpt4o" | "openai_gpt" => "GPT Image".to_string(),
        "recraft" => "Recraft".to_string(),
        "grok" | "aurora" => "Grok".to_string(),
        "kandinsky" => "Kandinsky".to_string(),
        "leonardo" => "Leonardo".to_string(),
        "playground" => "Playground".to_string(),
        "sora" => "Sora".to_string(),
        "wan" => "Wan".to_string(),
        "seedream" => "Seedream".to_string(),
        "qwen" => "Qwen".to_string(),
        "reve" => "Reve".to_string(),
        "other" | "unknown" => "Other".to_string(),
        _ => title_case_key(key),
    }
}

fn title_case_key(key: &str) -> String {
    let words: Vec<String> = key
        .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(&chars.as_str().to_lowercase());
                    word
                }
                None => String::new(),
            }
        })
        .collect();

    if words.is_empty() {
        "Unknown".to_string()
    } else {
        words.join(" ")
    }
}

/// Parses a Google Cloud Vertex AI Verify AI `DetectContentResponse` JSON payload into
/// [`SynthIdReport`].
fn parse_synthid_response(value: &Value) -> Result<SynthIdReport, String> {
    if let Some(err) = value.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Vertex AI Verify AI returned an error");
        return Err(msg.to_string());
    }

    let likelihood_raw = value
        .get("aiGeneratedLikelihood")
        .or_else(|| value.get("ai_generated_likelihood"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let parsed_likelihood = likelihood_raw.and_then(parse_ai_likelihood);
    let c2pa_info = value.get("c2pa").and_then(parse_c2pa_entries);

    if parsed_likelihood.is_none() && c2pa_info.is_none() {
        return Err(
            "Vertex AI Verify AI response contained no recognized verification fields".to_string(),
        );
    }

    let (c2pa_present, c2pa_genai, c2pa_summary) = match c2pa_info {
        Some(info) => (info.present, info.genai, info.summary),
        None => (None, false, None),
    };

    let (detected, label) = match parsed_likelihood {
        Some((det, lbl)) => (det, lbl.to_string()),
        None if c2pa_genai => (Some(true), "GenAI C2PA manifest verified".to_string()),
        None => (None, "Verify AI check inconclusive".to_string()),
    };

    Ok(SynthIdReport {
        detected,
        label,
        c2pa_present,
        c2pa_genai,
        c2pa_summary,
    })
}

fn parse_ai_likelihood(raw: &str) -> Option<(Option<bool>, &'static str)> {
    let normalized: String = raw
        .trim()
        .to_ascii_uppercase()
        .chars()
        .map(|c| match c {
            '-' | ' ' => '_',
            _ => c,
        })
        .collect();

    match normalized.as_str() {
        "VERY_HIGH" => Some((Some(true), "Very high AI likelihood")),
        "HIGH" => Some((Some(true), "High AI likelihood")),
        "MEDIUM" => Some((None, "Medium AI likelihood")),
        "LOW" => Some((Some(false), "Low AI likelihood")),
        "VERY_LOW" => Some((Some(false), "Very low AI likelihood")),
        _ => None,
    }
}

struct ParsedC2pa {
    present: Option<bool>,
    genai: bool,
    summary: Option<String>,
}

fn parse_c2pa_entries(value: &Value) -> Option<ParsedC2pa> {
    let entries: Vec<&Value> = match value {
        Value::Array(arr) => arr.iter().filter(|v| v.is_object()).collect(),
        Value::Object(_) => vec![value],
        _ => return None,
    };

    if entries.is_empty() {
        return None;
    }

    let mut saw_valid = false;
    let mut saw_not_detected = false;
    let mut saw_invalid = false;
    let mut saw_recognized = false;
    let mut genai = false;
    let mut details: Vec<String> = Vec::new();

    for entry in entries {
        let outcome = entry
            .get("outcome")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_uppercase());

        match outcome.as_deref() {
            Some("VALID_MANIFEST") => {
                saw_recognized = true;
                saw_valid = true;

                let manifest = entry.get("manifest");
                if let Some(signer) = extract_c2pa_signer(entry, manifest) {
                    push_unique(&mut details, shorten(&signer, 48));
                }
                if let Some(model) = extract_c2pa_model(entry, manifest) {
                    push_unique(&mut details, shorten(&model, 48));
                }

                let creation_types = extract_c2pa_creation_types(entry, manifest);
                for ct in &creation_types {
                    if is_genai_creation_type(ct) {
                        genai = true;
                    }
                    push_unique(&mut details, format_creation_type(ct));
                }
                if !genai && has_genai_action(manifest) {
                    genai = true;
                }
            }
            Some("NOT_DETECTED") => {
                saw_recognized = true;
                saw_not_detected = true;
            }
            Some("INVALID_MANIFEST") => {
                saw_recognized = true;
                saw_invalid = true;
            }
            Some("UNSUPPORTED_FORMAT") => {
                saw_recognized = true;
            }
            _ => {}
        }
    }

    if !saw_recognized {
        return None;
    }

    let (present, summary) = if saw_valid {
        let text = if details.is_empty() {
            "C2PA valid".to_string()
        } else {
            format!(
                "C2PA valid ({})",
                details.into_iter().take(3).collect::<Vec<_>>().join(", ")
            )
        };
        (Some(true), Some(text))
    } else if saw_not_detected {
        (Some(false), None)
    } else if saw_invalid {
        (None, Some("C2PA invalid".to_string()))
    } else {
        (None, None)
    };

    Some(ParsedC2pa {
        present,
        genai,
        summary,
    })
}

fn push_unique(list: &mut Vec<String>, item: String) {
    let trimmed = item.trim();
    if trimmed.is_empty() {
        return;
    }
    if !list
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        list.push(trimmed.to_string());
    }
}

fn extract_c2pa_signer(entry: &Value, manifest: Option<&Value>) -> Option<String> {
    let from_manifest = manifest.and_then(|m| {
        m.get("signerOrganization")
            .or_else(|| m.get("signer_organization"))
            .or_else(|| m.get("signerCommonName"))
            .or_else(|| m.get("signer_common_name"))
            .and_then(Value::as_str)
    });
    let from_entry = entry.get("signer").and_then(|s| {
        s.as_str().or_else(|| {
            s.get("organization")
                .or_else(|| s.get("commonName"))
                .or_else(|| s.get("name"))
                .and_then(Value::as_str)
        })
    });

    from_manifest
        .or(from_entry)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_c2pa_model(entry: &Value, manifest: Option<&Value>) -> Option<String> {
    let from_entry = entry
        .get("generatingModel")
        .or_else(|| entry.get("generating_model"))
        .and_then(Value::as_str);
    let from_manifest = manifest.and_then(|m| {
        m.get("generatingModel")
            .or_else(|| m.get("generating_model"))
            .and_then(Value::as_str)
    });

    from_entry
        .or(from_manifest)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_c2pa_creation_types(entry: &Value, manifest: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    for source in [
        entry
            .get("creationTypes")
            .or_else(|| entry.get("creation_types")),
        manifest.and_then(|m| m.get("creationTypes").or_else(|| m.get("creation_types"))),
    ]
    .into_iter()
    .flatten()
    {
        match source {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        push_unique(&mut out, s.to_string());
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => {
                push_unique(&mut out, s.trim().to_string());
            }
            _ => {}
        }
    }
    out
}

fn is_genai_creation_type(raw: &str) -> bool {
    let upper = raw.trim().to_ascii_uppercase();
    upper.contains("GENAI")
        || upper.contains("AI_GENERATED")
        || upper.contains("TRAINED_ALGORITHMIC")
}

fn has_genai_action(manifest: Option<&Value>) -> bool {
    let Some(actions) = manifest
        .and_then(|m| m.get("actions"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    actions.iter().any(|action| {
        let text = action
            .as_str()
            .or_else(|| {
                action
                    .get("digitalSourceType")
                    .or_else(|| action.get("digital_source_type"))
                    .or_else(|| action.get("action"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        is_genai_creation_type(text)
    })
}

fn format_creation_type(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "FULLY_GENAI_CREATION" => "fully GenAI".to_string(),
        "GENAI_EDITED" | "COMPOSITE_WITH_GENAI" => "GenAI edited".to_string(),
        "HUMAN_CREATION" | "DIGITAL_CAPTURE" => "human/camera capture".to_string(),
        _ => title_case_key(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_config_helpers_handle_present_missing_and_blank_values() {
        let empty = ProviderConfig {
            sightengine_user: None,
            sightengine_secret: None,
            sightengine_base: DEFAULT_SIGHTENGINE_BASE.to_string(),
            vertex_verify_project: None,
            vertex_verify_url: None,
            vertex_verify_token: None,
        };
        assert!(!empty.has_sightengine());
        assert!(!empty.has_synthid());
        assert_eq!(empty.vertex_verify_endpoint(), None);

        let half = ProviderConfig {
            sightengine_user: Some("user123".to_string()),
            sightengine_secret: Some("   ".to_string()),
            sightengine_base: DEFAULT_SIGHTENGINE_BASE.to_string(),
            vertex_verify_project: Some("my-gcp-project".to_string()),
            vertex_verify_url: None,
            vertex_verify_token: Some(String::new()),
        };
        assert!(!half.has_sightengine());
        assert!(!half.has_synthid());
        assert_eq!(
            half.vertex_verify_endpoint().as_deref(),
            Some(
                "https://aiplatform.googleapis.com/v1/projects/my-gcp-project/locations/global/publishers/google/models/ai-content-detection:detectContent"
            )
        );

        let blank_base = ProviderConfig {
            sightengine_user: Some("user123".to_string()),
            sightengine_secret: Some("secret456".to_string()),
            sightengine_base: "///".to_string(),
            vertex_verify_project: None,
            vertex_verify_url: None,
            vertex_verify_token: None,
        };
        assert!(!blank_base.has_sightengine());

        let project_only = ProviderConfig {
            sightengine_user: Some("user123".to_string()),
            sightengine_secret: Some("secret456".to_string()),
            sightengine_base: "https://api.sightengine.com/".to_string(),
            vertex_verify_project: Some("my-gcp-project".to_string()),
            vertex_verify_url: None,
            vertex_verify_token: Some("ya29.token".to_string()),
        };
        assert!(project_only.has_sightengine());
        assert!(project_only.has_synthid());

        // Explicit VERTEX_VERIFY_AI_URL takes precedence over VERTEX_VERIFY_AI_PROJECT.
        let url_override = ProviderConfig {
            vertex_verify_url: Some("https://custom.verify.example/v1:detectContent".to_string()),
            ..project_only
        };
        assert_eq!(
            url_override.vertex_verify_endpoint().as_deref(),
            Some("https://custom.verify.example/v1:detectContent")
        );
        assert!(url_override.has_synthid());
    }

    #[test]
    fn parse_sightengine_success_with_generator_breakdown() {
        let json = serde_json::json!({
            "status": "success",
            "request": { "id": "req_123" },
            "type": {
                "ai_generated": 0.96
            },
            "genai": {
                "confidence": 0.92,
                "details": {
                    "flux": 0.06,
                    "midjourney": 0.89,
                    "dalle": 0.04,
                    "stable_diffusion": 0.12,
                    "firefly": 0.07,
                    "ideogram": 0.08,
                    "gpt_image": 0.15,
                    "custom_model_v2": 0.05
                }
            }
        });

        let report = parse_sightengine_response(&json).unwrap();
        assert_eq!(report.ai_generated, 0.96);
        assert_eq!(report.confidence, Some(0.92));
        // Filtered >= 0.05 (dalle dropped), sorted descending, capped at top 5.
        assert_eq!(
            report.generators,
            vec![
                ("Midjourney".to_string(), 0.89),
                ("GPT Image".to_string(), 0.15),
                ("Stable Diffusion".to_string(), 0.12),
                ("Ideogram".to_string(), 0.08),
                ("Adobe Firefly".to_string(), 0.07),
            ]
        );
    }

    #[test]
    fn parse_sightengine_minimal_response_without_details() {
        let json = serde_json::json!({
            "status": "success",
            "type": {
                "ai_generated": 1.42
            },
            "genai": {
                "robust_ai_generated": 0.88
            }
        });

        let report = parse_sightengine_response(&json).unwrap();
        assert_eq!(report.ai_generated, 1.0);
        assert_eq!(report.confidence, Some(0.88));
        assert!(report.generators.is_empty());

        let bare = serde_json::json!({
            "status": "success",
            "type": { "ai_generated": 0.03 }
        });
        let bare_report = parse_sightengine_response(&bare).unwrap();
        assert_eq!(bare_report.ai_generated, 0.03);
        assert_eq!(bare_report.confidence, None);
        assert!(bare_report.generators.is_empty());
    }

    #[test]
    fn parse_sightengine_failure_and_quota_error() {
        let quota = serde_json::json!({
            "status": "failure",
            "error": {
                "type": "usage_limit",
                "code": 20,
                "message": "Monthly usage limit reached"
            }
        });
        let err = parse_sightengine_response(&quota).unwrap_err();
        assert!(err.to_ascii_lowercase().contains("limit"), "{err}");

        let bad_media = serde_json::json!({
            "status": "failure",
            "error": {
                "type": "media_error",
                "message": "Unable to read image"
            }
        });
        let err = parse_sightengine_response(&bad_media).unwrap_err();
        assert_eq!(err, "Unable to read image");

        let creds = serde_json::json!({
            "status": "failure",
            "error": {
                "type": "credentials_error",
                "message": "Invalid api_secret"
            }
        });
        let err = parse_sightengine_response(&creds).unwrap_err();
        assert!(err.contains("authentication"), "{err}");
    }

    #[test]
    fn display_generator_name_maps_known_and_title_cases_unknown() {
        assert_eq!(display_generator_name("midjourney"), "Midjourney");
        assert_eq!(display_generator_name("flux"), "Flux");
        assert_eq!(
            display_generator_name("stable_diffusion"),
            "Stable Diffusion"
        );
        assert_eq!(display_generator_name("dalle"), "DALL-E");
        assert_eq!(display_generator_name("firefly"), "Adobe Firefly");
        assert_eq!(display_generator_name("ideogram"), "Ideogram");
        assert_eq!(display_generator_name("imagen"), "Google Imagen");
        assert_eq!(display_generator_name("gpt"), "GPT Image");
        assert_eq!(display_generator_name("gpt_image"), "GPT Image");
        assert_eq!(display_generator_name("nano_banana_pro"), "Nano Banana Pro");
    }

    #[test]
    fn safe_filename_strips_paths_quotes_and_falls_back_to_mime() {
        assert_eq!(
            safe_filename("../../cat\"pic.png", "image/png"),
            "catpic.png"
        );
        assert_eq!(safe_filename("", "image/jpeg; charset=binary"), "image.jpg");
        assert_eq!(safe_filename("   ", "image/webp"), "image.webp");
        assert_eq!(safe_filename("", "unknown"), "image.png");
    }

    #[test]
    fn http_errors_are_friendly_and_scrub_secrets() {
        let se_secrets = ["u_secret_user", "s_super_secret"];
        let rate_msg = sightengine_http_error(
            StatusCode::TOO_MANY_REQUESTS,
            br#"{"status":"failure","error":{"message":"rate limit for s_super_secret"}}"#,
            &se_secrets,
        );
        assert!(
            rate_msg.to_ascii_lowercase().contains("rate limit"),
            "{rate_msg}"
        );
        assert!(!rate_msg.contains("s_super_secret"), "{rate_msg}");

        let bad_req = sightengine_http_error(
            StatusCode::BAD_REQUEST,
            br#"{"status":"failure","error":{"message":"bad request for u_secret_user / s_super_secret"}}"#,
            &se_secrets,
        );
        assert!(!bad_req.contains("u_secret_user"), "{bad_req}");
        assert!(!bad_req.contains("s_super_secret"), "{bad_req}");
        assert!(bad_req.contains("[redacted]"), "{bad_req}");

        let token = ["ya29.very_secret_token"];
        let vertex_err = synthid_http_error(
            StatusCode::BAD_REQUEST,
            br#"{"error":{"message":"invalid token ya29.very_secret_token"}}"#,
            &token,
        );
        assert!(
            !vertex_err.contains("ya29.very_secret_token"),
            "{vertex_err}"
        );
        assert!(vertex_err.contains("[redacted]"), "{vertex_err}");

        let vertex_auth = synthid_http_error(
            StatusCode::FORBIDDEN,
            br#"{"error":{"message":"denied ya29.very_secret_token"}}"#,
            &token,
        );
        assert!(
            !vertex_auth.contains("ya29.very_secret_token"),
            "{vertex_auth}"
        );
        assert!(vertex_auth.contains("allowlist"), "{vertex_auth}");
    }

    #[test]
    fn parse_detect_content_response_all_likelihoods_and_c2pa() {
        let very_high = serde_json::json!({
            "aiGeneratedLikelihood": "VERY_HIGH",
            "c2pa": [
                {
                    "outcome": "VALID_MANIFEST",
                    "manifest": {
                        "signerOrganization": "Google LLC",
                        "creationTypes": ["FULLY_GENAI_CREATION"]
                    }
                }
            ]
        });
        let report = parse_synthid_response(&very_high).unwrap();
        assert_eq!(report.detected, Some(true));
        assert_eq!(report.label, "Very high AI likelihood");
        assert_eq!(report.c2pa_present, Some(true));
        assert!(report.c2pa_genai);
        assert_eq!(
            report.c2pa_summary.as_deref(),
            Some("C2PA valid (Google LLC, fully GenAI)")
        );

        let high = serde_json::json!({
            "aiGeneratedLikelihood": "HIGH",
            "c2pa": [
                {
                    "outcome": "NOT_DETECTED"
                }
            ]
        });
        let report = parse_synthid_response(&high).unwrap();
        assert_eq!(report.detected, Some(true));
        assert_eq!(report.label, "High AI likelihood");
        assert_eq!(report.c2pa_present, Some(false));
        assert!(!report.c2pa_genai);
        assert_eq!(report.c2pa_summary, None);

        let medium = serde_json::json!({
            "aiGeneratedLikelihood": "MEDIUM"
        });
        let report = parse_synthid_response(&medium).unwrap();
        assert_eq!(report.detected, None);
        assert_eq!(report.label, "Medium AI likelihood");
        assert_eq!(report.c2pa_present, None);

        let low = serde_json::json!({
            "aiGeneratedLikelihood": "LOW",
            "c2pa": [
                {
                    "outcome": "INVALID_MANIFEST"
                }
            ]
        });
        let report = parse_synthid_response(&low).unwrap();
        assert_eq!(report.detected, Some(false));
        assert_eq!(report.label, "Low AI likelihood");
        assert_eq!(report.c2pa_present, None);
        assert_eq!(report.c2pa_summary.as_deref(), Some("C2PA invalid"));

        let very_low = serde_json::json!({
            "aiGeneratedLikelihood": "VERY_LOW",
            "c2pa": [
                {
                    "outcome": "NOT_DETECTED"
                }
            ]
        });
        let report = parse_synthid_response(&very_low).unwrap();
        assert_eq!(report.detected, Some(false));
        assert_eq!(report.label, "Very low AI likelihood");
        assert_eq!(report.c2pa_present, Some(false));

        let err_payload = serde_json::json!({
            "error": { "message": "model unavailable" }
        });
        assert_eq!(
            parse_synthid_response(&err_payload).unwrap_err(),
            "model unavailable"
        );

        let empty = serde_json::json!({});
        assert!(parse_synthid_response(&empty).is_err());
    }

    #[tokio::test]
    async fn unconfigured_oversized_and_unsupported_mime_short_circuit_without_network() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let unconfigured = ProviderConfig {
            sightengine_user: None,
            sightengine_secret: None,
            sightengine_base: DEFAULT_SIGHTENGINE_BASE.to_string(),
            vertex_verify_project: None,
            vertex_verify_url: None,
            vertex_verify_token: None,
        };
        assert_eq!(
            check_sightengine(&client, &unconfigured, b"png", "a.png", "image/png").await,
            SightengineOutcome::NotConfigured
        );
        assert_eq!(
            check_synthid(&client, &unconfigured, b"png", "image/png").await,
            SynthIdOutcome::Unavailable
        );

        let configured = ProviderConfig {
            vertex_verify_project: Some("my-project".to_string()),
            vertex_verify_token: Some("ya29.secret_bearer".to_string()),
            ..unconfigured
        };

        // Oversized (> 20 MiB) short-circuits locally and never leaks bearer token.
        let oversized = vec![0u8; MAX_SYNTHID_BYTES + 1];
        match check_synthid(&client, &configured, &oversized, "image/png").await {
            SynthIdOutcome::Error(msg) => {
                assert!(msg.contains("20 MiB"), "{msg}");
                assert!(!msg.contains("ya29.secret_bearer"), "{msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }

        // Unsupported image format (GIF) short-circuits cleanly without network.
        match check_synthid(&client, &configured, b"GIF89a...", "image/gif").await {
            SynthIdOutcome::Error(msg) => {
                assert!(msg.contains("JPEG/PNG/WebP"), "{msg}");
                assert!(!msg.contains("ya29.secret_bearer"), "{msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }
}
