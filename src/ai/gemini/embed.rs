//! Google Gemini Embeddings REST API helper, plus vector packing and cosine similarity.
//!
//! Calls `POST /v1beta/models/{model}:embedContent` (single text) and
//! `POST /v1beta/models/{model}:batchEmbedContents` (batch of texts). Reads `GEMINI_API_KEY`
//! from the environment; when the key is missing, the async helpers return `Ok(None)` so
//! callers can fall back to keyword search without errors.
//!
//! Reference: <https://ai.google.dev/api/embeddings>

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use super::{BASE_URL, RETRY_WAITS};
use crate::ai::api::{self, error_message};
use crate::util::env_key;

/// Default Gemini embedding model.
pub const DEFAULT_MODEL: &str = "gemini-embedding-001";
/// Default output vector dimensionality (Matryoshka truncation to keep SQLite small and scans fast).
pub const DEFAULT_DIMS: usize = 768;
/// Maximum number of texts Gemini's `:batchEmbedContents` accepts in one request.
const MAX_BATCH_SIZE: usize = 100;
/// HTTP statuses considered transient and retried via [`api::send_retrying`].
const RETRY_STATUSES: [u16; 5] = [429, 500, 502, 503, 504];

/// Hint to Gemini's embedding model about how the embedded text will be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskType {
    /// Text being stored/indexed for later retrieval (a memory chunk).
    RetrievalDocument,
    /// A search query being matched against stored documents.
    RetrievalQuery,
}

impl TaskType {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskType::RetrievalDocument => "RETRIEVAL_DOCUMENT",
            TaskType::RetrievalQuery => "RETRIEVAL_QUERY",
        }
    }
}

/// Whether `GEMINI_API_KEY` is present in the environment (never reads or logs the key value).
pub fn has_api_key() -> bool {
    env_key("GEMINI_API_KEY").is_some()
}

/// Strips a leading `models/` prefix if present so callers can pass either
/// `"gemini-embedding-001"` or `"models/gemini-embedding-001"`.
fn bare_model(model: &str) -> &str {
    let trimmed = model.trim();
    let bare = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    if bare.is_empty() { DEFAULT_MODEL } else { bare }
}

/// Builds the JSON payload for a single `:embedContent` request.
fn build_embed_body(model: &str, text: &str, task: TaskType, output_dims: Option<usize>) -> Value {
    let model = bare_model(model);
    let mut body = json!({
        "model": format!("models/{model}"),
        "content": {
            "parts": [{"text": text}]
        },
        "taskType": task.as_str(),
    });
    if let Some(dims) = output_dims {
        body["outputDimensionality"] = json!(dims);
    }
    body
}

/// Builds the JSON payload for a `:batchEmbedContents` request.
fn build_batch_body(
    model: &str,
    texts: &[&str],
    task: TaskType,
    output_dims: Option<usize>,
) -> Value {
    let requests: Vec<Value> = texts
        .iter()
        .map(|text| build_embed_body(model, text, task, output_dims))
        .collect();
    json!({ "requests": requests })
}

/// Parses a vector of `f32` values from an embedding object (`{"values": [...]}`).
fn parse_values(embedding: &Value) -> anyhow::Result<Vec<f32>> {
    let arr = embedding["values"]
        .as_array()
        .context("Gemini embedding response missing values array")?;
    if arr.is_empty() {
        bail!("Gemini embedding response returned an empty vector");
    }
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let f = v
            .as_f64()
            .context("Gemini embedding value is not a number")? as f32;
        if !f.is_finite() {
            bail!("Gemini embedding response contained a non-finite value");
        }
        out.push(f);
    }
    Ok(out)
}

/// Parses the response body of `:embedContent`.
fn parse_embed_response(body: &Value) -> anyhow::Result<Vec<f32>> {
    parse_values(&body["embedding"])
}

/// Parses the response body of `:batchEmbedContents`, verifying the returned count matches
/// `expected`.
fn parse_batch_response(body: &Value, expected: usize) -> anyhow::Result<Vec<Vec<f32>>> {
    let list = body["embeddings"]
        .as_array()
        .context("Gemini batch embedding response missing embeddings array")?;
    if list.len() != expected {
        bail!(
            "Gemini batch embedding returned {} vectors for {expected} inputs",
            list.len()
        );
    }
    list.iter().map(parse_values).collect()
}

/// Embeds a single text using Gemini's `:embedContent` endpoint.
///
/// Returns `Ok(None)` cleanly when `GEMINI_API_KEY` is not set.
pub async fn embed_text(
    http: &reqwest::Client,
    model: &str,
    text: &str,
    task: TaskType,
    output_dims: Option<usize>,
) -> anyhow::Result<Option<Vec<f32>>> {
    embed_text_with_key(
        http,
        env_key("GEMINI_API_KEY").as_deref(),
        model,
        text,
        task,
        output_dims,
    )
    .await
}

async fn embed_text_with_key(
    http: &reqwest::Client,
    key: Option<&str>,
    model: &str,
    text: &str,
    task: TaskType,
    output_dims: Option<usize>,
) -> anyhow::Result<Option<Vec<f32>>> {
    let Some(key) = key else {
        return Ok(None);
    };
    let bare = bare_model(model);
    let url = format!("{BASE_URL}/v1beta/models/{bare}:embedContent");
    let body = build_embed_body(bare, text, task, output_dims);

    let response = api::send_retrying(
        "Gemini Embeddings",
        || http.post(&url).header("x-goog-api-key", key).json(&body),
        &RETRY_STATUSES,
        &RETRY_WAITS,
    )
    .await
    .context("couldn't reach Gemini Embeddings")?;

    let status = response.status();
    if !status.is_success() {
        let err_body = response.text().await.unwrap_or_default();
        bail!(
            "Gemini Embeddings answered {status}: {}",
            error_message(&err_body)
        );
    }
    let json: Value = response
        .json()
        .await
        .context("reading Gemini Embeddings response")?;
    Ok(Some(parse_embed_response(&json)?))
}

/// Embeds a batch of texts using Gemini's `:batchEmbedContents` endpoint, automatically
/// splitting into requests of at most 100 items.
///
/// Returns `Ok(None)` cleanly when `GEMINI_API_KEY` is not set.
pub async fn embed_batch(
    http: &reqwest::Client,
    model: &str,
    texts: &[&str],
    task: TaskType,
    output_dims: Option<usize>,
) -> anyhow::Result<Option<Vec<Vec<f32>>>> {
    embed_batch_with_key(
        http,
        env_key("GEMINI_API_KEY").as_deref(),
        model,
        texts,
        task,
        output_dims,
    )
    .await
}

async fn embed_batch_with_key(
    http: &reqwest::Client,
    key: Option<&str>,
    model: &str,
    texts: &[&str],
    task: TaskType,
    output_dims: Option<usize>,
) -> anyhow::Result<Option<Vec<Vec<f32>>>> {
    let Some(key) = key else {
        return Ok(None);
    };
    if texts.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let bare = bare_model(model);
    let url = format!("{BASE_URL}/v1beta/models/{bare}:batchEmbedContents");

    let mut all = Vec::with_capacity(texts.len());
    for chunk in texts.chunks(MAX_BATCH_SIZE) {
        let body = build_batch_body(bare, chunk, task, output_dims);
        let response = api::send_retrying(
            "Gemini Embeddings",
            || http.post(&url).header("x-goog-api-key", key).json(&body),
            &RETRY_STATUSES,
            &RETRY_WAITS,
        )
        .await
        .context("couldn't reach Gemini Embeddings")?;

        let status = response.status();
        if !status.is_success() {
            let err_body = response.text().await.unwrap_or_default();
            bail!(
                "Gemini Embeddings answered {status}: {}",
                error_message(&err_body)
            );
        }
        let json: Value = response
            .json()
            .await
            .context("reading Gemini batch embeddings response")?;
        all.extend(parse_batch_response(&json, chunk.len())?);
    }
    Ok(Some(all))
}

/// Packs a slice of `f32` values into little-endian bytes for storage in a SQLite BLOB.
pub fn pack_vector(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

/// Unpacks little-endian bytes back into a `Vec<f32>`. Returns `None` if `bytes.len()` is not
/// a multiple of 4.
pub fn unpack_vector(bytes: &[u8]) -> Option<Vec<f32>> {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    Some(chunks.iter().copied().map(f32::from_le_bytes).collect())
}

/// Cosine similarity between two equal-length `f32` vectors, in `[-1.0, 1.0]`.
/// Returns `0.0` for empty, mismatched-length, zero-norm, or non-finite inputs.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let (x, y) = (f64::from(x), f64::from(y));
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 || !denom.is_finite() || !dot.is_finite() {
        return 0.0;
    }
    (dot / denom) as f32
}

/// Zero-allocation cosine similarity between a packed little-endian `f32` BLOB `a` and an
/// `f32` slice `b` whose L2 norm `b_norm` (`sqrt(sum(y*y))`) was precomputed once. Returns
/// `0.0` for empty, malformed (`a.len() % 4 != 0`), mismatched-length, zero-norm, or
/// non-finite inputs.
pub fn cosine_similarity_bytes(a: &[u8], b: &[f32], b_norm: f32) -> f32 {
    let (chunks, remainder) = a.as_chunks::<4>();
    if !remainder.is_empty() || chunks.is_empty() || chunks.len() != b.len() {
        return 0.0;
    }
    if b_norm <= 0.0 || !b_norm.is_finite() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    for (&bytes, &y) in chunks.iter().zip(b.iter()) {
        let x = f64::from(f32::from_le_bytes(bytes));
        let y = f64::from(y);
        dot += x * y;
        norm_a += x * x;
    }
    let denom = norm_a.sqrt() * f64::from(b_norm);
    if denom == 0.0 || !denom.is_finite() || !dot.is_finite() {
        return 0.0;
    }
    (dot / denom) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_and_unpacks_vectors_round_trip() {
        let original = vec![0.0_f32, -1.5, 0.25, std::f32::consts::PI, 42.0];
        let packed = pack_vector(&original);
        assert_eq!(packed.len(), original.len() * 4);
        assert_eq!(unpack_vector(&packed), Some(original));
        assert_eq!(unpack_vector(&[]), Some(Vec::new()));
        assert_eq!(unpack_vector(&[1, 2, 3]), None);
    }

    #[test]
    fn computes_cosine_similarity_accurately() {
        let a = [1.0_f32, 0.0, 0.0];
        let b = [0.0_f32, 1.0, 0.0];
        let c = [2.0_f32, 0.0, 0.0];
        let d = [-1.0_f32, 0.0, 0.0];

        assert!((cosine_similarity(&a, &c) - 1.0).abs() < 1e-6);
        assert!(cosine_similarity(&a, &b).abs() < 1e-6);
        assert!((cosine_similarity(&a, &d) + 1.0).abs() < 1e-6);

        // Edge cases: empty, mismatched lengths, zero vector.
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert_eq!(cosine_similarity(&a, &[1.0, 2.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 2.0]), 0.0);

        // Unpacked blob matches direct cosine similarity.
        let v1 = [0.6_f32, 0.8, -0.2, 0.1];
        let v2 = [0.3_f32, 0.7, 0.5, -0.4];
        let expected = cosine_similarity(&v1, &v2);
        let blob = pack_vector(&v2);
        let unpacked = unpack_vector(&blob).unwrap();
        assert!((cosine_similarity(&v1, &unpacked) - expected).abs() < 1e-6);

        let v1_norm = v1.iter().map(|&x| x * x).sum::<f32>().sqrt();
        assert!((cosine_similarity_bytes(&blob, &v1, v1_norm) - expected).abs() < 1e-6);
        assert_eq!(cosine_similarity_bytes(&[1, 2, 3], &v1, v1_norm), 0.0);
        assert_eq!(cosine_similarity_bytes(&[], &[], 0.0), 0.0);
        assert_eq!(cosine_similarity_bytes(&blob, &v1, 0.0), 0.0);
    }

    #[tokio::test]
    async fn missing_api_key_returns_none_cleanly() {
        let client = reqwest::Client::new();
        assert_eq!(
            embed_text_with_key(
                &client,
                None,
                DEFAULT_MODEL,
                "hello",
                TaskType::RetrievalQuery,
                Some(DEFAULT_DIMS),
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(
            embed_batch_with_key(
                &client,
                None,
                DEFAULT_MODEL,
                &["hello", "world"],
                TaskType::RetrievalDocument,
                Some(DEFAULT_DIMS),
            )
            .await
            .unwrap(),
            None
        );
    }

    #[test]
    fn builds_and_parses_gemini_embedding_payloads() {
        let single = build_embed_body(
            "models/gemini-embedding-001",
            "hello world",
            TaskType::RetrievalQuery,
            Some(768),
        );
        assert_eq!(single["model"], "models/gemini-embedding-001");
        assert_eq!(single["taskType"], "RETRIEVAL_QUERY");
        assert_eq!(single["outputDimensionality"], 768);
        assert_eq!(single["content"]["parts"][0]["text"], "hello world");

        let no_dims = build_embed_body("", "hi", TaskType::RetrievalDocument, None);
        assert_eq!(no_dims["model"], format!("models/{DEFAULT_MODEL}"));
        assert!(no_dims.get("outputDimensionality").is_none());

        let batch = build_batch_body(
            DEFAULT_MODEL,
            &["first", "second"],
            TaskType::RetrievalDocument,
            Some(768),
        );
        assert_eq!(batch["requests"].as_array().unwrap().len(), 2);
        assert_eq!(
            batch["requests"][1]["content"]["parts"][0]["text"],
            "second"
        );

        let parsed = parse_embed_response(&json!({
            "embedding": { "values": [0.1, -0.2, 0.3] }
        }))
        .unwrap();
        assert_eq!(parsed, vec![0.1_f32, -0.2, 0.3]);

        let batch_parsed = parse_batch_response(
            &json!({
                "embeddings": [
                    { "values": [1.0, 2.0] },
                    { "values": [3.0, 4.0] }
                ]
            }),
            2,
        )
        .unwrap();
        assert_eq!(batch_parsed, vec![vec![1.0_f32, 2.0], vec![3.0_f32, 4.0]]);
        assert!(parse_batch_response(&json!({"embeddings": []}), 1).is_err());
    }
}
