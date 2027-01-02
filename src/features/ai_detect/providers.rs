//! External AI-image detection provider clients:
//! - Sightengine `genai` API (pixel classifier + generator breakdown)
//! - Optional Google Cloud Vertex AI Verify AI / SynthID webhook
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

    /// Returns `true` when both the Vertex AI Verify AI URL and bearer token are configured.
    pub fn has_synthid(&self) -> bool {
        non_empty(&self.vertex_verify_url).is_some()
            && non_empty(&self.vertex_verify_token).is_some()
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

/// Parsed result from Google Cloud Vertex AI Verify AI / SynthID.
#[derive(Debug, Clone, PartialEq)]
pub struct SynthIdReport {
    pub detected: Option<bool>,
    pub label: String,
    pub c2pa_present: Option<bool>,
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

/// Checks an image against an optional Google Cloud Vertex AI Verify AI / SynthID endpoint.
pub async fn check_synthid(
    client: &reqwest::Client,
    cfg: &ProviderConfig,
    bytes: &[u8],
    content_type: &str,
) -> SynthIdOutcome {
    if !cfg.has_synthid() {
        return SynthIdOutcome::Unavailable;
    }

    let Some(url) = non_empty(&cfg.vertex_verify_url) else {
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

    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mime = clean_mime(content_type);
    let mime_type = if mime.is_empty() { "image/png" } else { mime };
    let payload = serde_json::json!({
        "image": {
            "bytesBase64Encoded": encoded,
        },
        "mimeType": mime_type,
    });

    let response = match client
        .post(url)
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

/// Parses flexible Vertex AI Verify AI / SynthID JSON responses into [`SynthIdReport`].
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

    let root = unwrap_verify_root(value);

    let synth_node = first_field(
        root,
        &[
            "synthIdResult",
            "synth_id_result",
            "watermarkResult",
            "watermark_result",
            "synthId",
            "synth_id",
            "watermark",
        ],
    );
    let verdict_node = first_field(root, &["verdict", "decision", "status"]);
    let c2pa_node = first_field(
        root,
        &[
            "c2paResult",
            "c2pa_result",
            "c2pa",
            "c2paPresent",
            "c2pa_present",
            "contentCredentials",
            "content_credentials",
        ],
    );
    let top_detected = first_field(
        root,
        &["detected", "watermarkDetected", "watermark_detected"],
    );
    let top_label = first_str(root, &["label", "summary", "description"]);

    let recognized = synth_node.is_some()
        || verdict_node.is_some()
        || c2pa_node.is_some()
        || top_detected.is_some()
        || top_label.is_some();
    if !recognized {
        return Err(
            "Vertex AI Verify AI response contained no recognized verification fields".to_string(),
        );
    }

    let mut detected = synth_node
        .and_then(extract_detection)
        .or_else(|| verdict_node.and_then(extract_detection))
        .or_else(|| top_detected.and_then(extract_detection));

    let confidence = synth_node
        .and_then(extract_confidence)
        .or_else(|| verdict_node.and_then(extract_confidence))
        .or_else(|| extract_confidence(root));

    // If no explicit boolean/verdict was present, only keep `detected` as None (inconclusive).
    if detected.is_none()
        && let Some(node) = synth_node
        && let Some(nested) = first_field(node, &["verdict", "decision", "status", "result"])
    {
        detected = extract_detection(nested);
    }

    let c2pa_present = c2pa_node.and_then(extract_c2pa_present);

    let custom_label = synth_node
        .and_then(|node| first_str(node, &["label", "summary", "description"]))
        .or(top_label)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| shorten(s, 140));

    let label = custom_label.unwrap_or_else(|| match detected {
        Some(true) => match confidence {
            Some(score) => format!(
                "SynthID watermark detected ({}%)",
                (score.clamp(0.0, 1.0) * 100.0).round() as u8
            ),
            None => "SynthID watermark detected".to_string(),
        },
        Some(false) => "No SynthID watermark detected".to_string(),
        None => "SynthID check inconclusive".to_string(),
    });

    Ok(SynthIdReport {
        detected,
        label,
        c2pa_present,
    })
}

fn unwrap_verify_root(value: &Value) -> &Value {
    if let Some(first) = value
        .get("predictions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .filter(|v| v.is_object())
    {
        return first;
    }
    if let Some(inner) = value
        .get("verificationResult")
        .or_else(|| value.get("verification_result"))
        .or_else(|| value.get("result"))
        .filter(|v| v.is_object())
    {
        return inner;
    }
    value
}

fn first_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| value.get(*key))
}

fn first_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
}

fn extract_confidence(value: &Value) -> Option<f64> {
    let raw = value
        .get("confidence")
        .or_else(|| value.get("score"))
        .or_else(|| value.get("probability"))
        .and_then(Value::as_f64)?;
    raw.is_finite().then(|| raw.clamp(0.0, 1.0))
}

fn extract_detection(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(s) => parse_detection_str(s),
        Value::Object(_) => {
            for key in [
                "detected",
                "watermarkDetected",
                "watermark_detected",
                "hasWatermark",
                "has_watermark",
                "present",
            ] {
                if let Some(flag) = value.get(key).and_then(Value::as_bool) {
                    return Some(flag);
                }
            }
            for key in ["decision", "verdict", "status", "result", "state"] {
                if let Some(s) = value.get(key).and_then(Value::as_str)
                    && let Some(parsed) = parse_detection_str(s)
                {
                    return Some(parsed);
                }
            }
            None
        }
        _ => None,
    }
}

fn parse_detection_str(raw: &str) -> Option<bool> {
    let normalized: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            '-' | ' ' => '_',
            _ => c,
        })
        .collect();

    if normalized.is_empty() {
        return None;
    }

    // Check negative values first so "not_detected" never matches "detected".
    if matches!(
        normalized.as_str(),
        "not_detected"
            | "no_watermark"
            | "no_watermark_detected"
            | "no_synthid"
            | "unwatermarked"
            | "not_watermarked"
            | "absent"
            | "none"
            | "negative"
            | "not_found"
            | "not_present"
            | "missing"
            | "clean"
            | "false"
            | "no"
    ) || normalized.starts_with("not_")
        || normalized.starts_with("no_")
        || normalized.contains("_not_")
        || normalized.contains("_no_")
        || normalized.contains("unwatermarked")
    {
        return Some(false);
    }

    if matches!(
        normalized.as_str(),
        "inconclusive"
            | "uncertain"
            | "unknown"
            | "unspecified"
            | "indeterminate"
            | "possible"
            | "possibly_watermarked"
            | "maybe"
            | "unable_to_determine"
            | "unsupported"
    ) {
        return None;
    }

    if matches!(
        normalized.as_str(),
        "detected"
            | "watermark_detected"
            | "synthid_detected"
            | "watermarked"
            | "present"
            | "positive"
            | "found"
            | "confirmed"
            | "likely"
            | "likely_watermarked"
            | "ai_generated"
            | "true"
            | "yes"
    ) || normalized.contains("detected")
        || normalized.contains("watermarked")
    {
        return Some(true);
    }

    None
}

fn extract_c2pa_present(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(s) => parse_c2pa_str(s),
        Value::Object(_) => {
            for key in [
                "present", "detected", "hasC2pa", "has_c2pa", "valid", "found", "verified",
            ] {
                if let Some(flag) = value.get(key).and_then(Value::as_bool) {
                    return Some(flag);
                }
            }
            for key in ["status", "verdict", "decision", "result", "state"] {
                if let Some(s) = value.get(key).and_then(Value::as_str)
                    && let Some(parsed) = parse_c2pa_str(s)
                {
                    return Some(parsed);
                }
            }
            for key in ["manifests", "assertions"] {
                if let Some(arr) = value.get(key).and_then(Value::as_array) {
                    return Some(!arr.is_empty());
                }
            }
            None
        }
        _ => None,
    }
}

fn parse_c2pa_str(raw: &str) -> Option<bool> {
    let normalized: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            '-' | ' ' => '_',
            _ => c,
        })
        .collect();

    if matches!(
        normalized.as_str(),
        "absent"
            | "not_found"
            | "not_present"
            | "not_detected"
            | "no_c2pa"
            | "none"
            | "missing"
            | "false"
            | "no"
    ) || normalized.starts_with("not_")
        || normalized.starts_with("no_")
        || normalized.contains("_not_")
        || normalized.contains("_no_")
    {
        return Some(false);
    }

    if matches!(
        normalized.as_str(),
        "present" | "detected" | "valid" | "found" | "verified" | "true" | "yes"
    ) {
        return Some(true);
    }

    None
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
            vertex_verify_url: None,
            vertex_verify_token: None,
        };
        assert!(!empty.has_sightengine());
        assert!(!empty.has_synthid());

        let half = ProviderConfig {
            sightengine_user: Some("user123".to_string()),
            sightengine_secret: Some("   ".to_string()),
            sightengine_base: DEFAULT_SIGHTENGINE_BASE.to_string(),
            vertex_verify_url: Some("https://verify.example/v1:verify".to_string()),
            vertex_verify_token: Some(String::new()),
        };
        assert!(!half.has_sightengine());
        assert!(!half.has_synthid());

        let blank_base = ProviderConfig {
            sightengine_user: Some("user123".to_string()),
            sightengine_secret: Some("secret456".to_string()),
            sightengine_base: "///".to_string(),
            vertex_verify_url: None,
            vertex_verify_token: None,
        };
        assert!(!blank_base.has_sightengine());

        let full = ProviderConfig {
            sightengine_user: Some("user123".to_string()),
            sightengine_secret: Some("secret456".to_string()),
            sightengine_base: "https://api.sightengine.com/".to_string(),
            vertex_verify_url: Some("https://verify.example/v1:verify".to_string()),
            vertex_verify_token: Some("ya29.token".to_string()),
        };
        assert!(full.has_sightengine());
        assert!(full.has_synthid());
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
    fn parse_synthid_detected_not_detected_and_inconclusive() {
        let detected = serde_json::json!({
            "synthIdResult": {
                "decision": "WATERMARK_DETECTED",
                "confidence": 0.97
            },
            "c2paResult": {
                "present": true
            }
        });
        let report = parse_synthid_response(&detected).unwrap();
        assert_eq!(report.detected, Some(true));
        assert_eq!(report.label, "SynthID watermark detected (97%)");
        assert_eq!(report.c2pa_present, Some(true));

        let not_detected = serde_json::json!({
            "watermarkResult": {
                "status": "NOT_DETECTED"
            },
            "c2paResult": "ABSENT"
        });
        let report = parse_synthid_response(&not_detected).unwrap();
        assert_eq!(report.detected, Some(false));
        assert_eq!(report.label, "No SynthID watermark detected");
        assert_eq!(report.c2pa_present, Some(false));

        for negative_status in [
            "WATERMARK_NOT_DETECTED",
            "SYNTHID_NOT_DETECTED",
            "IMAGE_NOT_WATERMARKED",
            "IMAGE_UNWATERMARKED",
        ] {
            let neg = serde_json::json!({
                "synthIdResult": { "decision": negative_status },
                "c2paResult": "C2PA_NOT_PRESENT"
            });
            let neg_report = parse_synthid_response(&neg).unwrap();
            assert_eq!(
                neg_report.detected,
                Some(false),
                "expected Some(false) for {negative_status}"
            );
            assert_eq!(neg_report.c2pa_present, Some(false));
        }

        let inconclusive = serde_json::json!({
            "verdict": "INCONCLUSIVE"
        });
        let report = parse_synthid_response(&inconclusive).unwrap();
        assert_eq!(report.detected, None);
        assert_eq!(report.label, "SynthID check inconclusive");
        assert_eq!(report.c2pa_present, None);

        let wrapped = serde_json::json!({
            "predictions": [{
                "synthIdResult": "DETECTED",
                "c2paResult": { "manifests": [{"title": "Google"}] }
            }]
        });
        let report = parse_synthid_response(&wrapped).unwrap();
        assert_eq!(report.detected, Some(true));
        assert_eq!(report.label, "SynthID watermark detected");
        assert_eq!(report.c2pa_present, Some(true));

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
    async fn unconfigured_and_oversized_guards_short_circuit_without_network() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let unconfigured = ProviderConfig {
            sightengine_user: None,
            sightengine_secret: None,
            sightengine_base: DEFAULT_SIGHTENGINE_BASE.to_string(),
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

        let oversized_cfg = ProviderConfig {
            vertex_verify_url: Some("https://verify.example/v1:verify".to_string()),
            vertex_verify_token: Some("ya29.secret_bearer".to_string()),
            ..unconfigured
        };
        let oversized = vec![0u8; MAX_SYNTHID_BYTES + 1];
        match check_synthid(&client, &oversized_cfg, &oversized, "image/png").await {
            SynthIdOutcome::Error(msg) => {
                assert!(msg.contains("20 MiB"), "{msg}");
                assert!(!msg.contains("ya29.secret_bearer"), "{msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }
}
