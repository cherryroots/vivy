//! Claude, through Anthropic's Messages API, called directly over HTTP.
//!
//! One request per round: `POST /v1/messages` with `"stream": true`. Claude keeps nothing
//! between requests, so each one carries the whole conversation (see `messages.rs`), and
//! the streamed answer is read back block by block (see `collect.rs`).
//!
//! What Claude gets besides the bot's own tools:
//! - web search and web fetch, run on Anthropic's side;
//! - code execution in a container, also on Anthropic's side, kept per channel so files
//!   stay around between answers, with Anthropic's skills for making office files;
//!
//! Pictures and attached files go through the Files API: uploaded once, then sent by ID.
//! The IDs are kept in SQLite (see `uploads.rs`), so they stay the same after a restart.
//! Attached files and pictures are also copied into the code execution container, and files
//! the code saves come back as Files API IDs, which [`Claude::download_file`] fetches.
//!
//! What each response cost is added to [`Spend`] (see `price.rs`).
//!
//! Jobs nobody waits on (`batch` in their [`Job`] settings) go through the Message Batches
//! API instead, at half price (see `batch.rs`).
//!
//! API reference: <https://platform.claude.com/docs/en/api/messages>

mod batch;
pub mod billing;
mod collect;
pub mod keep_warm;
mod messages;
mod price;
mod uploads;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use self::collect::Collector;
pub use self::keep_warm::{KeepWarm, MIGRATIONS as KEEP_WARM_MIGRATIONS};
pub use self::uploads::MIGRATIONS as UPLOAD_MIGRATIONS;
use self::uploads::Uploads;
use super::api::{self, error_message};
use super::fallback::ApiError;
use super::spend::{Spend, Used};
use super::sse::SseParser;
use super::{
    CachedMediaRef, ChatEvent, ChatProvider, ChatRequest, Done, GeneratedFile, Input, Job, Part,
    Turn, job_settings,
};
use crate::util::media::ModelImage;

pub(crate) const API: &str = "https://api.anthropic.com/v1";
pub(crate) const VERSION: &str = "2023-06-01";
/// Lets a request say what to do with earlier thinking when the conversation changed
/// (`block_binding`), and reports what was left out.
const THINKING_BETA: &str = "thinking-binding-controls-2026-08-01";
/// `fallbacks: "default"`: when the model declines, the API retries on another one.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// `thinking.display: "updates"`: the short notes Claude writes between tool calls ("Found
/// the message, now checking the reminders") come back as readable text.
const UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
/// Uploads are deleted by Anthropic after this long, so storage doesn't pile up. (The
/// Files API takes 1 hour to 90 days.)
const UPLOAD_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Pictures are made smaller to fit this many pixels a side. Claude rejects bigger ones
/// once a request holds more than 20 pictures, which a long conversation can.
const MAX_IMAGE_SIDE: u32 = 2000;
/// ... and this many bytes (Claude takes up to 10 MB).
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// How often one answer may pause (a long run of built-in tools) and be continued.
const MAX_PAUSES: usize = 5;
/// The cheap model background jobs like describing emoji use (see [`Job::builtin`]).
const CHEAP_MODEL: &str = "claude-haiku-5-5";
/// Payloads above this byte threshold offload base64 encoding to `spawn_blocking`.
const ASYNC_BASE64_THRESHOLD: usize = 64 * 1024;
/// Maximum bytes downloaded when re-fetching an expired [`Part::CachedUpload`] URL.
const MAX_CACHED_DOWNLOAD_BYTES: usize = 20 * 1024 * 1024;
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(6)];

/// `[ai.claude]` in config.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ClaudeConfig {
    pub model: String,
    /// How much it thinks: "low", "medium", "high", "xhigh" or "max".
    pub effort: String,
    /// The most tokens one round may write, thinking included.
    pub max_tokens: u32,
    /// Let it run code, which also lets it open attached files.
    pub code_execution: bool,
    /// The most web searches one request may make ($0.01 each). Past it, she answers with
    /// what she found. 0 means no limit.
    pub web_search_max_uses: u32,
    /// When the model declines, let the API retry on another Claude model.
    pub fallbacks: bool,
    /// Hold most tool descriptions back until Claude searches for them on demand
    /// (`tool_search_tool_bm25_20251119` + `defer_loading: true`). Only turns on when a
    /// request has at least 8 custom tools; `memory` always stays loaded eagerly.
    pub defer_tools: bool,
    /// USD a month; the log channel gets a warning at 80% and 100%. 0 turns that off.
    pub monthly_budget: f64,
    /// With `ANTHROPIC_ADMIN_KEY` in `.env`, read Anthropic's bill hourly and use it in
    /// place of the estimate.
    pub billed_spend: bool,
    /// Show on the status message how much input came from the prompt cache this month.
    pub show_cache_hits: bool,
    /// Show on the status message what each job (chat, chime-ins, ...) cost this month.
    pub show_job_costs: bool,
    /// Anthropic's skills loaded into the code execution container, for making
    /// spreadsheets ("xlsx"), documents ("docx"), slides ("pptx") and PDFs ("pdf").
    pub skills: Vec<String>,
    /// Keep the system prompt and tools in the prompt cache for an hour instead of five
    /// minutes, for chat answers and chime-ins. Writing it costs 2x the input price
    /// instead of 1.25x, but it's shared by every channel, so an answer after a quiet
    /// stretch still reads it at a twentieth of the price.
    pub cache_prompt_for_an_hour: bool,
    /// Keep that cache from expiring: this many minutes after chat last used it, a ping
    /// reads it again (see `keep_warm.rs`). Under 60, since the cache lasts an hour; 0
    /// turns pings off. Needs `cache_prompt_for_an_hour`.
    pub keep_cache_warm_minutes: u32,
    /// Stop pinging this many hours after the last chat: longer, the pings cost more than
    /// writing the cache once.
    pub keep_cache_warm_hours: u32,
    /// How long a job with `batch` waits for its batch, at most. Past it, the batch is
    /// canceled and the request is sent the normal way, at full price.
    pub batch_wait_minutes: u32,
    /// Settings per job, like `[ai.claude.jobs.mood]` (see [`Job`]).
    pub jobs: HashMap<String, Job>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        ClaudeConfig {
            model: "claude-opus-5-5".to_string(),
            effort: "medium".to_string(),
            max_tokens: 32_000,
            code_execution: true,
            web_search_max_uses: 5,
            fallbacks: true,
            defer_tools: true,
            monthly_budget: 100.0,
            billed_spend: true,
            show_cache_hits: true,
            show_job_costs: true,
            skills: ["xlsx", "docx", "pptx", "pdf"].map(String::from).to_vec(),
            cache_prompt_for_an_hour: true,
            keep_cache_warm_minutes: 58,
            keep_cache_warm_hours: 36,
            batch_wait_minutes: 60,
            jobs: HashMap::new(),
        }
    }
}

/// What a picture or file is, for finding its upload again: a hash of the bytes and their
/// length.
///
/// Saved keys outlive the program (see `uploads.rs`), so the hash must never change. Rust's
/// own `DefaultHasher` may change between releases, so this uses FNV-1a (128-bit), a simple
/// hash with fixed constants: <http://www.isthe.com/chongo/tech/comp/fnv/>.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentKey(u128, usize);

impl ContentKey {
    pub fn of(data: &[u8]) -> ContentKey {
        const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
        const PRIME: u128 = 0x0000000001000000000000000000013b;
        let mut hash = OFFSET;
        for &byte in data {
            hash ^= u128::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
        ContentKey(hash, data.len())
    }

    /// The key as text, for the database: "<hash in hex>-<length>".
    fn to_text(self) -> String {
        format!("{:032x}-{}", self.0, self.1)
    }

    pub fn to_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[..16].copy_from_slice(&self.0.to_be_bytes());
        out[16..24].copy_from_slice(&(self.1 as u64).to_be_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let hash = u128::from_be_bytes(bytes[..16].try_into().expect("16-byte hash slice"));
        let len =
            u64::from_be_bytes(bytes[16..24].try_into().expect("8-byte length slice")) as usize;
        ContentKey(hash, len)
    }

    pub(super) fn from_text(text: &str) -> Option<Self> {
        let (hash_hex, len_str) = text.split_once('-')?;
        if hash_hex.len() != 32 {
            return None;
        }
        let hash = u128::from_str_radix(hash_hex, 16).ok()?;
        let len = len_str.parse::<usize>().ok()?;
        Some(ContentKey(hash, len))
    }
}

/// Maximum number of per-channel container IDs retained in memory.
const MAX_CONTAINERS: usize = 128;

#[derive(Default)]
struct ContainerCache {
    by_key: HashMap<String, String>,
    order: VecDeque<String>,
}

impl ContainerCache {
    fn get(&self, key: &str) -> Option<String> {
        self.by_key.get(key).cloned()
    }

    fn insert(&mut self, key: String, id: String) {
        if self.by_key.insert(key.clone(), id).is_some() {
            self.order.retain(|k| k != &key);
            self.order.push_back(key);
            return;
        }
        self.order.push_back(key);
        while self.by_key.len() > MAX_CONTAINERS {
            if let Some(oldest) = self.order.pop_front() {
                self.by_key.remove(&oldest);
            }
        }
    }

    fn remove(&mut self, key: &str) {
        if self.by_key.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }
}

pub struct Claude {
    http: reqwest::Client,
    key: String,
    base_url: String,
    config: ClaudeConfig,
    /// Files uploaded so far, saved in the database.
    uploads: Uploads,
    /// The code execution container each cache key (a channel) used last.
    containers: Arc<Mutex<ContainerCache>>,
    /// Where what each response cost is added up; `None` in tests.
    spend: Option<Spend>,
    /// Keeps chat's cached prompt warm; each chat request reports to it.
    warm: KeepWarm,
}

/// What's needed to send requests from the task that reads the stream.
#[derive(Clone)]
struct Sender {
    http: reqwest::Client,
    key: String,
    base_url: String,
    betas: String,
}

impl Sender {
    fn new(http: &reqwest::Client, key: &str, base_url: &str, config: &ClaudeConfig) -> Sender {
        let mut betas = vec![THINKING_BETA, UPDATES_BETA];
        if config.fallbacks {
            betas.push(FALLBACK_BETA);
        }
        Sender {
            http: http.clone(),
            key: key.to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
            betas: betas.join(","),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base_url))
            .header("x-api-key", &self.key)
            .header("anthropic-version", VERSION)
    }

    /// Posts a Messages request, retrying a couple of times when Anthropic is busy.
    async fn messages(&self, body: &Value) -> anyhow::Result<reqwest::Response> {
        let request = || {
            self.request(reqwest::Method::POST, "/messages")
                .header("anthropic-beta", &self.betas)
                .json(body)
        };
        // 429: rate limited, 529: overloaded.
        let response =
            api::send_retrying("Claude", request, &[429, 500, 502, 503, 529], &RETRY_WAITS)
                .await
                .context("couldn't reach Claude")?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let text = response.text().await.unwrap_or_default();
        Err(ApiError {
            provider: "claude",
            status,
            message: error_message(&text),
        }
        .into())
    }

    /// Sends a request with a JSON body (or none) and reads the JSON answer.
    async fn json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let mut request = self
            .request(method, path)
            .header("anthropic-beta", &self.betas);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.context("couldn't reach Claude")?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ApiError {
                provider: "claude",
                status,
                message: error_message(&text),
            }
            .into());
        }
        serde_json::from_str(&text).context("Claude sent invalid JSON")
    }

    /// The name of a file Claude's code saved.
    async fn file_name(&self, id: &str) -> anyhow::Result<String> {
        let response = self
            .request(reqwest::Method::GET, &format!("/files/{id}"))
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("looking up file {id} failed with {}", response.status());
        }
        let metadata: Value = response.json().await?;
        Ok(metadata["filename"].as_str().unwrap_or(id).to_string())
    }
}

impl Claude {
    pub fn new(
        http: reqwest::Client,
        key: String,
        config: ClaudeConfig,
        spend: Option<Spend>,
    ) -> Claude {
        // The database comes along with the spend, which keeps it for its own tables.
        let db = spend.as_ref().map(|spend| spend.db().clone());
        let base_url = API.to_string();
        let warm = KeepWarm::new(
            Sender::new(&http, &key, &base_url, &config),
            spend.clone(),
            config.keep_cache_warm_minutes,
            config.keep_cache_warm_hours,
        );
        Claude {
            http,
            key,
            base_url,
            config,
            uploads: Uploads::new(db),
            containers: Arc::new(Mutex::new(ContainerCache::default())),
            spend,
            warm,
        }
    }

    /// Overrides the Anthropic API base URL (for mock-HTTP integration tests).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self.warm = KeepWarm::new(
            Sender::new(&self.http, &self.key, &self.base_url, &self.config),
            self.spend.clone(),
            self.config.keep_cache_warm_minutes,
            self.config.keep_cache_warm_hours,
        );
        self
    }

    /// What keeps chat's cached prompt warm, for its loop ([`KeepWarm::run`]). `None`
    /// when that's off, or the prompt is only cached for five minutes.
    pub fn keep_warm(&self) -> Option<KeepWarm> {
        let config = &self.config;
        let on = config.cache_prompt_for_an_hour
            && (1..60).contains(&config.keep_cache_warm_minutes)
            && config.keep_cache_warm_hours > 0;
        on.then(|| self.warm.clone())
    }

    fn sender(&self) -> Sender {
        Sender::new(&self.http, &self.key, &self.base_url, &self.config)
    }

    /// How `request` runs: its job's model, effort and built-in tools.
    fn run_for(&self, request: &ChatRequest) -> Run {
        let config = &self.config;
        let job = job_settings(&config.jobs, request.job, Some(CHEAP_MODEL));
        let (default_model, default_effort) = if request.job == "chime" {
            (CHEAP_MODEL, "low")
        } else {
            (config.model.as_str(), config.effort.as_str())
        };
        // A job's own tools: the bot's tools only (no conversation to continue) means
        // one round, so caching the conversation would only cost the write.
        Run {
            model: job.model.unwrap_or_else(|| default_model.to_string()),
            effort: job.effort.unwrap_or_else(|| default_effort.to_string()),
            web: job.web.unwrap_or(true),
            code: job.code.unwrap_or(true) && config.code_execution,
            cache_ttl: if config.cache_prompt_for_an_hour && request.job == "chat" {
                "1h"
            } else {
                "5m"
            },
            cache_conversation: !request.tools.is_empty(),
        }
    }

    /// Whether `job` waits for a batch (see `batch.rs`) instead of streaming.
    fn batched(&self, job: &str) -> bool {
        self.config.batch_wait_minutes > 0
            && job_settings(&self.config.jobs, job, Some(CHEAP_MODEL)).batch == Some(true)
    }

    /// The JSON body of a request.
    fn request_body(&self, request: &ChatRequest, run: &Run, conversation: Vec<Value>) -> Value {
        let config = &self.config;
        let mut body = json!({
            "model": run.model,
            "max_tokens": config.max_tokens,
            "stream": true,
            "system": messages::system(&request.system, run.cache_ttl),
            "messages": conversation,
            "tools": messages::tools(
                &request.tools,
                run.web,
                config.web_search_max_uses,
                run.code,
                config.defer_tools,
            ),
            // Thinking can't be turned off; effort sets how much. When an earlier turn
            // changed, the thinking after it is left out instead of failing the request.
            "thinking": {
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            },
            "output_config": {"effort": run.effort},
        });
        if !request.tools.is_empty() {
            // Claude writes its progress notes between tool calls into thinking blocks,
            // which come back empty unless asked for. The rest of its thinking stays
            // hidden either way.
            body["thinking"]["display"] = json!("updates");
        }
        if request.answer_now {
            // The tools stay listed, so the cached system prompt and tools still match.
            body["tool_choice"] = json!({"type": "none"});
        }
        if run.cache_conversation {
            // Caches the conversation up to its newest message, for the next request.
            body["cache_control"] = json!({"type": "ephemeral"});
        }
        // Haiku has no other model to retry on.
        if config.fallbacks && !run.model.starts_with("claude-haiku") {
            body["fallbacks"] = json!("default");
        }
        if run.code && !config.skills.is_empty() {
            let skills: Vec<Value> = config
                .skills
                .iter()
                .map(|id| json!({"type": "anthropic", "skill_id": id, "version": "latest"}))
                .collect();
            body["container"] = json!({"skills": skills});
        }
        if run.code
            && let Some(id) = self.containers.lock().unwrap().get(&request.cache_key)
        {
            set_container(&mut body, Some(&id));
        }
        body
    }

    /// Uploads the pictures and files of `turns` that aren't uploaded yet, and returns the
    /// IDs of all of them. One that fails to upload is left out and sent another way.
    async fn upload_all(&self, turns: &[Turn]) -> HashMap<ContentKey, String> {
        // Each picture and file once, found by its bytes or cached key.
        let mut wanted = Vec::new();
        for part in turns.iter().flat_map(|t| &t.parts) {
            let key = match part {
                Part::Image(image) => ContentKey::of(&image.data),
                Part::File(file) => ContentKey::of(&file.data),
                Part::CachedUpload { key, .. } => ContentKey::from_bytes(key),
                _ => continue,
            };
            if !wanted.iter().any(|(k, _)| *k == key) {
                wanted.push((key, part));
            }
        }
        // A few at a time, so a message with many pictures doesn't wait for each in turn.
        const PARALLEL_UPLOADS: usize = 4;
        let mut ids = HashMap::new();
        for group in wanted.chunks(PARALLEL_UPLOADS) {
            let uploads = group.iter().map(|&(key, part)| self.upload_part(key, part));
            ids.extend(join_all(uploads).await.into_iter().flatten());
        }
        ids
    }

    async fn fetch_cached_url_bytes(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        if self.base_url != API
            && (url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:"))
        {
            let response = self.http.get(url).send().await?.error_for_status()?;
            return Ok(response.bytes().await?.to_vec());
        }
        crate::util::media::download(url, MAX_CACHED_DOWNLOAD_BYTES).await
    }

    /// The ID of one picture or file: saved from before, or uploaded now. None when the
    /// upload failed.
    async fn upload_part(&self, key: ContentKey, part: &Part) -> Option<(ContentKey, String)> {
        if let Some(id) = self.uploads.get(key, Utc::now()).await {
            if let Part::Image(image) = part
                && too_big(&image.data)
            {
                self.uploads
                    .rename_url_for_key(key, &image_name(image))
                    .await;
            }
            return Some((key, id));
        }
        if let Part::CachedUpload {
            url, mime, name, ..
        } = part
        {
            let raw = match self.fetch_cached_url_bytes(url).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!("couldn't re-download expired cached upload {name}: {err:#}");
                    return None;
                }
            };
            if mime.starts_with("image/") {
                let img = match crate::util::media::decode_or_convert_image(raw).await {
                    Ok(img) => img,
                    Err(err) => {
                        warn!("couldn't decode re-downloaded image {name}: {err:#}");
                        return None;
                    }
                };
                let new_key = ContentKey::of(&img.data);
                let final_name = image_name(&img);
                let smaller = crate::util::media::shrink_image(
                    img.data.clone(),
                    img.mime,
                    MAX_IMAGE_SIDE,
                    MAX_IMAGE_BYTES,
                )
                .await;
                let (upload_mime, upload_bytes): (&str, &[u8]) = match &smaller {
                    Some(small) => (small.mime, &small.data),
                    None => (img.mime, &img.data),
                };
                return match self
                    .upload(new_key, &final_name, upload_mime, upload_bytes)
                    .await
                {
                    Ok(id) => {
                        self.uploads
                            .put_url(url, new_key, img.mime, &final_name)
                            .await;
                        Some((key, id))
                    }
                    Err(err) => {
                        warn!("couldn't re-upload {final_name} to Claude: {err:#}");
                        None
                    }
                };
            }
            let new_key = ContentKey::of(&raw);
            return match self.upload(new_key, name, mime, &raw).await {
                Ok(id) => {
                    self.uploads.put_url(url, new_key, mime, name).await;
                    Some((key, id))
                }
                Err(err) => {
                    warn!("couldn't re-upload {name} to Claude: {err:#}");
                    None
                }
            };
        }

        match part {
            Part::Image(image) => {
                let name = image_name(image);
                // Big pictures are made smaller first. The upload is still found by the
                // original's bytes, so this happens once per picture.
                let smaller = crate::util::media::shrink_image(
                    image.data.clone(),
                    image.mime,
                    MAX_IMAGE_SIDE,
                    MAX_IMAGE_BYTES,
                )
                .await;
                let (mime, upload_bytes): (&str, &[u8]) = match &smaller {
                    Some(small) => (small.mime, &small.data),
                    None => (image.mime, &image.data),
                };
                match self.upload(key, &name, mime, upload_bytes).await {
                    Ok(id) => {
                        if too_big(&image.data) {
                            self.uploads.rename_url_for_key(key, &name).await;
                        }
                        Some((key, id))
                    }
                    Err(err) => {
                        warn!("couldn't upload {name} to Claude: {err:#}");
                        None
                    }
                }
            }
            Part::File(file) => {
                let name = &file.name;
                match self.upload(key, name, &file.mime, &file.data).await {
                    Ok(id) => Some((key, id)),
                    Err(err) => {
                        warn!("couldn't upload {name} to Claude: {err:#}");
                        None
                    }
                }
            }
            _ => None,
        }
    }

    async fn upload(
        &self,
        key: ContentKey,
        name: &str,
        mime: &str,
        data: &[u8],
    ) -> anyhow::Result<String> {
        let file = reqwest::multipart::Part::bytes(data.to_vec())
            .file_name(name.to_string())
            .mime_str(mime)?;
        let form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("expires_in_seconds", UPLOAD_LIFETIME.as_secs().to_string());
        let response = self
            .sender()
            .request(reqwest::Method::POST, "/files")
            .multipart(form)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("uploading failed with {status}: {}", error_message(&body));
        }
        let uploaded: Value = response.json().await?;
        let id = uploaded["id"]
            .as_str()
            .context("the upload has no ID")?
            .to_string();
        debug!("uploaded {name} to Claude as {id}");
        self.uploads.put(key, &id, expires_at(&uploaded)).await;
        Ok(id)
    }

    /// Uploads what's new in `turns` and builds the request. Returns it with the upload IDs
    /// it uses.
    async fn prepare(
        &self,
        request: &ChatRequest,
        turns: &[Turn],
    ) -> (Value, HashMap<ContentKey, String>) {
        let uploaded = self.upload_all(turns).await;
        let run = self.run_for(request);
        let setup = messages::setup(
            &json!(messages::system(&request.system, run.cache_ttl)),
            &json!(messages::tools(
                &request.tools,
                run.web,
                self.config.web_search_max_uses,
                run.code,
                self.config.defer_tools,
            )),
        );
        let pre_encoded = pre_encode_inline_media(turns, &uploaded).await;
        let conversation = messages::to_messages_with_base64(
            turns,
            &run.model,
            &setup,
            &uploaded,
            run.code,
            &pre_encoded,
        );
        (self.request_body(request, &run, conversation), uploaded)
    }
}

impl Claude {
    /// Reads `answer` in a task of its own, and returns where its events arrive.
    fn answer(
        &self,
        sender: Sender,
        request: &ChatRequest,
        body: Value,
        answer: Answer,
    ) -> mpsc::Receiver<anyhow::Result<ChatEvent>> {
        let (events, receiver) = mpsc::channel(64);
        let containers = self.containers.clone();
        let cache_key = request.cache_key.clone();
        let spend = self.spend.clone().map(|spend| (spend, request.job));
        tokio::spawn(async move {
            let result = read_answer(&sender, spend.as_ref(), body, answer, &events).await;
            let done = match result {
                Ok(Some((done, container))) => {
                    if let Some(container) = container {
                        containers.lock().unwrap().insert(cache_key, container);
                    }
                    Ok(ChatEvent::Done(done))
                }
                // The receiver is gone (the answer was stopped).
                Ok(None) => return,
                Err(err) => Err(err),
            };
            let _ = events.send(done).await;
        });
        receiver
    }
}

/// Where an answer comes from: a stream, or the whole message from a batch.
enum Answer {
    Stream(reqwest::Response),
    Batched(Value),
}

/// How one request runs, from its job's settings (see [`Job`]) and `[ai.claude]`.
struct Run {
    model: String,
    effort: String,
    /// Web search and web fetch.
    web: bool,
    /// Code execution, with the skills.
    code: bool,
    /// How long the system prompt and tools stay cached: "5m" or "1h".
    cache_ttl: &'static str,
    /// Whether the conversation is cached too, for a next round.
    cache_conversation: bool,
}

/// When an upload expires, from the Files API's answer (`expires_at`, RFC 3339), or from
/// the lifetime asked for when the answer doesn't say.
fn expires_at(uploaded: &Value) -> DateTime<Utc> {
    uploaded["expires_at"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now() + UPLOAD_LIFETIME)
}

/// The uploads a failed request names as gone (expired or deleted). When the error says a
/// file is missing without naming which, all of the request's uploads count, so they're all
/// uploaded again. `None` when the error isn't about a missing file.
fn missing_files(
    err: &anyhow::Error,
    uploaded: &HashMap<ContentKey, String>,
) -> Option<Vec<String>> {
    let api = err.downcast_ref::<ApiError>()?;
    let message = api.message.to_lowercase();
    let missing = ["not found", "expired", "does not exist", "no longer"]
        .iter()
        .any(|words| message.contains(words));
    if !api.status.is_client_error() || !message.contains("file") || !missing {
        return None;
    }
    let ids: Vec<String> = uploaded.values().cloned().collect();
    if ids.is_empty() {
        return None;
    }
    let named: Vec<String> = ids
        .iter()
        .filter(|id| api.message.contains(id.as_str()))
        .cloned()
        .collect();
    Some(if named.is_empty() { ids } else { named })
}

/// Encodes large (> 64 KiB) inline images/PDFs off the Tokio runtime before building the
/// JSON conversation body.
async fn pre_encode_inline_media(
    turns: &[Turn],
    uploaded: &HashMap<ContentKey, String>,
) -> HashMap<ContentKey, String> {
    let mut to_encode: Vec<(ContentKey, Arc<Vec<u8>>)> = Vec::new();
    for part in turns.iter().flat_map(|t| &t.parts) {
        match part {
            Part::Image(image) if image.data.len() > ASYNC_BASE64_THRESHOLD => {
                let key = ContentKey::of(&image.data);
                if !uploaded.contains_key(&key) && !to_encode.iter().any(|(k, _)| *k == key) {
                    to_encode.push((key, image.data.clone()));
                }
            }
            Part::File(file)
                if file.mime == "application/pdf" && file.data.len() > ASYNC_BASE64_THRESHOLD =>
            {
                let key = ContentKey::of(&file.data);
                if !uploaded.contains_key(&key) && !to_encode.iter().any(|(k, _)| *k == key) {
                    to_encode.push((key, file.data.clone()));
                }
            }
            Part::ToolResult { images, .. } => {
                for image in images {
                    if image.data.len() > ASYNC_BASE64_THRESHOLD
                        && image.data.len().div_ceil(3) * 4 <= MAX_IMAGE_BYTES
                    {
                        let key = ContentKey::of(&image.data);
                        if !to_encode.iter().any(|(k, _)| *k == key) {
                            to_encode.push((key, image.data.clone()));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if to_encode.is_empty() {
        return HashMap::new();
    }
    tokio::task::spawn_blocking(move || {
        to_encode
            .into_iter()
            .map(|(key, data)| {
                (
                    key,
                    base64::engine::general_purpose::STANDARD.encode(&*data),
                )
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Whether a picture is over [`MAX_IMAGE_SIDE`] or [`MAX_IMAGE_BYTES`], so it's made
/// smaller before uploading. Only reads the size in the picture's header.
fn too_big(data: &[u8]) -> bool {
    if data.len() > MAX_IMAGE_BYTES {
        return true;
    }
    image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .is_some_and(|(width, height)| width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE)
}

/// A picture's file name, which is also its name in the code execution container (see
/// [`ModelImage::file_name`]). One that's made smaller is uploaded as a JPEG.
fn image_name(image: &ModelImage) -> String {
    let name = image.file_name();
    if !too_big(&image.data) {
        return name;
    }
    let stem = name
        .rsplit_once('.')
        .map_or(name.as_str(), |(stem, _)| stem);
    format!("{stem}.jpeg")
}

/// Sets (or with `None`, removes) the ID of the code execution container to use. The
/// container's skills stay.
fn set_container(body: &mut Value, id: Option<&str>) {
    let Some(fields) = body.as_object_mut() else {
        return;
    };
    let container = fields.entry("container").or_insert_with(|| json!({}));
    match id {
        Some(id) => container["id"] = json!(id),
        None => {
            if let Some(container) = container.as_object_mut() {
                container.remove("id");
            }
        }
    }
    if container.as_object().is_some_and(|c| c.is_empty()) {
        fields.remove("container");
    }
}

/// Whether a failed request failed because its code execution container is gone.
fn container_gone(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiError>().is_some_and(|e| {
        e.status.is_client_error() && e.message.to_lowercase().contains("container")
    })
}

/// Distinguishes guild chat turns from DM turns so `KeepWarm` protects established guild
/// caches against single-turn DM eviction.
fn is_guild_request(request: &ChatRequest, turns: &[Turn]) -> bool {
    request.cache_key.starts_with("discord:guild:")
        || turns
            .iter()
            .flat_map(|t| &t.parts)
            .any(|p| matches!(p, Part::System(s) if s.contains("<vivy_mood>")))
}

/// What a failed Claude Messages request needs to drop before retrying: an expired code
/// execution container, missing uploads, or both when they expired together.
fn recovery_needed(
    err: &anyhow::Error,
    has_container: bool,
    uploaded: &HashMap<ContentKey, String>,
    retried_container: bool,
    retried_files: bool,
) -> (bool, Option<Vec<String>>) {
    let drop_container = !retried_container && has_container && container_gone(err);
    let gone_files = if !retried_files {
        missing_files(err, uploaded)
    } else {
        None
    };
    (drop_container, gone_files)
}

#[async_trait]
impl ChatProvider for Claude {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn sends_full_history(&self) -> bool {
        true
    }

    fn supports_cached_media_refs(&self) -> bool {
        true
    }

    async fn cached_upload_for_url(&self, canonical_url: &str) -> Option<CachedMediaRef> {
        let entry = self.uploads.get_url(canonical_url, Utc::now()).await?;
        Some(CachedMediaRef {
            key: entry.key.to_bytes(),
            mime: entry.mime,
            name: entry.name,
        })
    }

    async fn record_uploaded_url(&self, url: &str, key: [u8; 32], mime: &str, name: &str) {
        self.uploads
            .put_url(url, ContentKey::from_bytes(&key), mime, name)
            .await;
    }

    async fn stream(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
        // Claude never hands out a continuation, so the input is always the whole
        // conversation; `After` only shows up if a caller mixed providers.
        let turns = match &request.input {
            Input::Full(turns) => turns,
            Input::After { new, .. } => new,
        };
        let (mut body, uploaded) = self.prepare(&request, turns).await;
        let sender = self.sender();
        if self.batched(request.job) {
            let wait = Duration::from_secs(u64::from(self.config.batch_wait_minutes) * 60);
            match batch::send(&sender, &body, wait).await {
                Ok(message) => {
                    return Ok(self.answer(sender, &request, body, Answer::Batched(message)));
                }
                Err(err) if !super::fallback::retry_without_flex(&err) => {
                    return Err(err);
                }
                Err(err) => warn!(
                    "Claude's batch for {} failed, sending it the normal way: {err:#}",
                    request.job
                ),
            }
        }
        let mut started = Utc::now();
        let mut result = sender.messages(&body).await;
        // Containers and uploads both expire; check container_gone before/alongside
        // missing_files so when both expire together, `prepare` doesn't re-attach the
        // stale container ID.
        let mut retried_container = false;
        let mut retried_files = false;
        while let Err(err) = &result {
            let (drop_container, gone_files) = recovery_needed(
                err,
                body["container"].get("id").is_some(),
                &uploaded,
                retried_container,
                retried_files,
            );
            if !drop_container && gone_files.is_none() {
                break;
            }
            if drop_container {
                info!("the code execution container expired, starting a new one");
                self.containers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request.cache_key);
                set_container(&mut body, None);
                retried_container = true;
            }
            if let Some(gone) = gone_files {
                info!("{} Claude uploads are gone, uploading again", gone.len());
                self.uploads.forget(&gone).await;
                (body, _) = self.prepare(&request, turns).await;
                retried_files = true;
            }
            started = Utc::now();
            result = sender.messages(&body).await;
        }
        let response = result?;
        let is_guild = is_guild_request(&request, turns);
        // Only once the request worked, using when it started (the cache's hour counts from then).
        self.warm.used(&body, request.job, started, is_guild).await;
        Ok(self.answer(sender, &request, body, Answer::Stream(response)))
    }

    async fn download_file(&self, file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
        let response = self
            .sender()
            .request(
                reqwest::Method::GET,
                &format!("/files/{}/content", file.location),
            )
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "downloading {} failed with {status}: {}",
                file.filename,
                error_message(&body)
            );
        }
        Ok(response.bytes().await?.to_vec())
    }

    async fn maintain_uploads(&self, now: DateTime<Utc>) {
        self.uploads.prune_expired(now).await;
    }
}

/// Reads the streamed answer into `events`, continuing it when Claude pauses. Returns the
/// finished round and its container, or `None` when nobody is listening anymore.
/// When Claude leaves out earlier thinking because the conversation changed, it may say
/// what changed in this header (`pattern=…` and the first changed path). Anthropic hasn't
/// published it, so it's only logged, to find what the bot sent differently.
fn log_thinking_note(response: &reqwest::Response) {
    if let Some(note) = response
        .headers()
        .get("anthropic-thinking-prefix-mismatch")
        .and_then(|value| value.to_str().ok())
    {
        info!("Claude says what changed before the left-out thinking: {note}");
    }
}

async fn read_answer(
    sender: &Sender,
    spend: Option<&(Spend, &'static str)>,
    mut body: Value,
    mut answer: Answer,
    events: &mpsc::Sender<anyhow::Result<ChatEvent>>,
) -> anyhow::Result<Option<(Done, Option<String>)>> {
    let mut collector = Collector::default();
    let mut pauses = 0;
    loop {
        let batched = matches!(answer, Answer::Batched(_));
        let read = match &mut answer {
            Answer::Stream(response) => {
                log_thinking_note(response);
                read_response(&mut collector, response, events).await
            }
            Answer::Batched(message) => replay(&mut collector, message, events).await,
        };
        // What the response used so far costs even when it was stopped or failed partway.
        add_spend(spend, &collector, &body, batched).await;
        if !read? {
            return Ok(None);
        }

        match collector.stop_reason.as_deref() {
            // A long run of built-in tools paused; send everything back to continue.
            Some("pause_turn") if pauses < MAX_PAUSES => {
                let messages = body["messages"]
                    .as_array_mut()
                    .context("the request has no messages")?;
                // The collector holds every block of the answer so far, so later pauses
                // replace the assistant message the first one added instead of repeating it.
                if pauses > 0 {
                    messages.pop();
                }
                messages.push(json!({"role": "assistant", "content": collector.content}));
                pauses += 1;
                if let Some(id) = &collector.container {
                    set_container(&mut body, Some(id));
                }
                collector.continue_after_pause();
                // The rest of a paused batch comes the normal way: it's rare, and it
                // would wait in line again.
                answer = Answer::Stream(sender.messages(&body).await?);
            }
            Some("pause_turn") => bail!("Claude kept pausing ({MAX_PAUSES} times)"),
            Some("refusal") => {
                let category = collector.refusal_category().unwrap_or("no reason given");
                bail!("Claude declined to answer this ({category})");
            }
            _ => break,
        }
    }

    let container = collector.container.clone();
    if collector.model.as_deref() != body["model"].as_str() {
        info!(
            "another model answered: {}",
            collector.model.as_deref().unwrap_or("?")
        );
    }
    let finished = collector.finish();
    let files = join_all(finished.file_ids.into_iter().map(|id| async move {
        let filename = match sender.file_name(&id).await {
            Ok(name) => name,
            Err(err) => {
                warn!("couldn't look up a file Claude made: {err:#}");
                format!("{id}.bin")
            }
        };
        GeneratedFile {
            location: id,
            filename,
        }
    }))
    .await;
    let done = Done {
        continuation: None,
        tool_calls: finished.tool_calls,
        files,
        native: Value::Array(finished.content),
        setup: Some(messages::setup(&body["system"], &body["tools"])),
        model: body["model"].as_str().map(str::to_string),
    };
    Ok(Some((done, container)))
}

/// Reads one streamed response into `collector`, passing its events on. Returns `false`
/// when nobody is listening anymore (the answer was stopped).
async fn read_response(
    collector: &mut Collector,
    response: &mut reqwest::Response,
    events: &mpsc::Sender<anyhow::Result<ChatEvent>>,
) -> anyhow::Result<bool> {
    let mut parser = SseParser::default();
    loop {
        // A stream that sends nothing for a while ends with a timeout error (the HTTP
        // client's read timeout, see main.rs), which the fallback counts as down.
        let chunk = response
            .chunk()
            .await
            .context("reading Claude's answer failed")?;
        let Some(chunk) = chunk else {
            bail!("Claude's stream ended before the answer did");
        };
        for event in parser.push(&chunk)? {
            let data: Value =
                serde_json::from_str(&event.data).context("Claude sent invalid JSON")?;
            for chat_event in collector.push(&data)? {
                if events.send(Ok(chat_event)).await.is_err() {
                    return Ok(false);
                }
            }
            if data["type"] == "message_stop" {
                return Ok(true);
            }
        }
    }
}

/// Reads a batch's whole message into `collector` as if it had streamed (see
/// [`batch::events`]). Returns `false` when nobody is listening anymore.
async fn replay(
    collector: &mut Collector,
    message: &Value,
    events: &mpsc::Sender<anyhow::Result<ChatEvent>>,
) -> anyhow::Result<bool> {
    for data in batch::events(message) {
        for chat_event in collector.push(&data)? {
            if events.send(Ok(chat_event)).await.is_err() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Logs what one response used and adds what it cost to [`Spend`]. A batch's response
/// (`batched`) costs half.
async fn add_spend(
    spend: Option<&(Spend, &'static str)>,
    collector: &Collector,
    body: &Value,
    batched: bool,
) {
    let usage = collector.usage;
    // Nothing arrived (it failed before it started), so there's nothing to add.
    if usage == collect::Usage::default() {
        return;
    }
    debug!(
        "Claude used {} input tokens ({} read from cache, {} written to it) and wrote {}",
        usage.input, usage.cache_read, usage.cache_write, usage.output
    );
    if let Some((spend, job)) = spend {
        let model = collector.model.as_deref();
        let model = model.or(body["model"].as_str()).unwrap_or_default();
        let usd = price::cost(&usage, model, batched);
        let used = Used {
            usd,
            input: usage.input,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
        };
        spend.add(job, used).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{Role, ToolDef};

    fn client(config: ClaudeConfig) -> Claude {
        Claude::new(reqwest::Client::new(), "key".into(), config, None)
    }

    fn request() -> ChatRequest {
        ChatRequest {
            system: "Be nice.".into(),
            input: Input::Full(vec![Turn {
                role: Role::User,
                parts: vec![Part::Text("hi".into())],
            }]),
            tools: vec![ToolDef {
                name: "get_current_time",
                description: "Time.",
                parameters: json!({"type": "object", "properties": {}}),
            }],
            cache_key: "discord:1".into(),
            job: "chat",
            answer_now: false,
        }
    }

    fn body_of(claude: &Claude, request: &ChatRequest, conversation: Vec<Value>) -> Value {
        claude.request_body(request, &claude.run_for(request), conversation)
    }

    #[test]
    fn request_body() {
        let claude = client(ClaudeConfig::default());
        let body = body_of(&claude, &request(), vec![json!({"role": "user"})]);
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["output_config"], json!({"effort": "medium"}));
        assert_eq!(
            body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        // Chat has tools, so Claude's notes between them come back readable.
        assert_eq!(body["thinking"]["display"], "updates");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
        // Chat's system prompt and tools stay cached for an hour.
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "Be nice.", "cache_control": {"type": "ephemeral", "ttl": "1h"}}])
        );
        assert_eq!(body["tools"].as_array().unwrap().len(), 4);
        assert_eq!(body["container"]["skills"].as_array().unwrap().len(), 4);
        assert_eq!(
            body["container"]["skills"][0],
            json!({"type": "anthropic", "skill_id": "xlsx", "version": "latest"})
        );
        assert!(body["container"].get("id").is_none());
        assert_eq!(
            claude.sender().betas,
            "thinking-binding-controls-2026-08-01,thinking-display-updates-2026-08-18,server-side-fallback-2026-07-01"
        );

        // The channel's container is reused.
        claude
            .containers
            .lock()
            .unwrap()
            .insert("discord:1".into(), "container_1".into());
        let mut body = body_of(&claude, &request(), Vec::new());
        assert_eq!(body["container"]["id"], "container_1");
        // An expired container is dropped; the skills stay.
        set_container(&mut body, None);
        assert!(body["container"].get("id").is_none());
        assert!(body["container"]["skills"].is_array());

        let claude = client(ClaudeConfig {
            fallbacks: false,
            code_execution: false,
            ..ClaudeConfig::default()
        });
        let mut body = body_of(&claude, &request(), Vec::new());
        assert!(body.get("fallbacks").is_none());
        assert_eq!(body["tools"].as_array().unwrap().len(), 3);
        // No code execution, no skills, no container.
        assert!(body.get("container").is_none());
        set_container(&mut body, Some("container_2"));
        assert_eq!(body["container"], json!({"id": "container_2"}));
        set_container(&mut body, None);
        assert!(body.get("container").is_none());
        assert_eq!(
            claude.sender().betas,
            "thinking-binding-controls-2026-08-01,thinking-display-updates-2026-08-18"
        );
    }

    #[test]
    fn background_jobs_run_cheaper() {
        let claude = client(ClaudeConfig::default());
        let job = |job: &'static str, tools: Vec<ToolDef>| {
            let request = ChatRequest {
                job,
                answer_now: false,
                tools,
                ..request()
            };
            body_of(&claude, &request, Vec::new())
        };

        // Emoji: Haiku at low effort, no built-in tools, nothing cached past the prompt.
        let body = job("emoji", Vec::new());
        assert_eq!(body["model"], CHEAP_MODEL);
        assert_eq!(body["output_config"], json!({"effort": "low"}));
        assert!(body.get("fallbacks").is_none());
        assert_eq!(body["tools"], json!([]));
        assert!(body.get("container").is_none());
        assert!(body.get("cache_control").is_none());
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );

        // Mood: her own model at low effort.
        let body = job("mood", Vec::new());
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["output_config"], json!({"effort": "low"}));

        // Reflection: her model and effort, the web and the memory tool, no code.
        let body = job("reflection", request().tools);
        assert_eq!(body["output_config"], json!({"effort": "medium"}));
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["web_search", "web_fetch", "get_current_time"]);
        assert!(body.get("container").is_none());
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));

        // Chime-ins use the cheap model at low effort with 5m prompt cache (only chat gets 1h),
        // skipping web tools, code execution and its container.
        let chat = job("chat", request().tools);
        let chime = job("chime", request().tools);
        assert_eq!(chat["model"], "claude-opus-5-5");
        assert_eq!(
            chat["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(chime["model"], CHEAP_MODEL);
        assert_eq!(chime["output_config"], json!({"effort": "low"}));
        assert_eq!(
            chime["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(chime.get("container").is_none());
        let chime_tools: Vec<&str> = chime["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(chime_tools, ["get_current_time"]);

        // config.toml changes a job; what it leaves out keeps the built-in default, and
        // chat always uses the main model.
        let mut config = ClaudeConfig::default();
        config.jobs.insert(
            "emoji".into(),
            Job {
                model: Some("claude-sonnet-5-5".into()),
                ..Job::default()
            },
        );
        config.jobs.insert(
            "chat".into(),
            Job {
                model: Some("claude-sonnet-5-5".into()),
                ..Job::default()
            },
        );
        config.jobs.insert(
            "chime".into(),
            Job {
                model: Some("claude-sonnet-5-5".into()),
                effort: Some("high".into()),
                ..Job::default()
            },
        );
        let claude = client(config);
        let chime_override = ChatRequest {
            job: "chime",
            answer_now: false,
            ..request()
        };
        let chime_body = body_of(&claude, &chime_override, Vec::new());
        assert_eq!(chime_body["model"], "claude-sonnet-5-5");
        assert_eq!(chime_body["output_config"], json!({"effort": "high"}));
        assert_eq!(
            chime_body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        let emoji = ChatRequest {
            job: "emoji",
            answer_now: false,
            tools: Vec::new(),
            ..request()
        };
        let body = body_of(&claude, &emoji, Vec::new());
        assert_eq!(body["model"], "claude-sonnet-5-5");
        assert_eq!(body["output_config"], json!({"effort": "low"}));
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(
            body_of(&claude, &request(), Vec::new())["model"],
            "claude-opus-5-5"
        );
    }

    #[tokio::test]
    async fn big_pictures_are_made_smaller() {
        let encode = |width, height| {
            let mut out = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(width, height)
                .write_to(&mut out, image::ImageFormat::Png)
                .unwrap();
            out.into_inner()
        };
        assert_eq!(
            crate::util::media::shrink_image(
                Arc::new(encode(100, 50)),
                "image/png",
                MAX_IMAGE_SIDE,
                MAX_IMAGE_BYTES
            )
            .await,
            None
        );
        // The name says what's uploaded: the picture as it is, or a smaller JPEG.
        let named = |data| {
            let name = image_name(&ModelImage::new("image/png", data));
            name.rsplit_once('.').unwrap().1.to_string()
        };
        assert_eq!(named(encode(100, 50)), "png");
        assert_eq!(named(encode(4000, 1000)), "jpeg");
        let smaller = crate::util::media::shrink_image(
            Arc::new(encode(4000, 1000)),
            "image/png",
            MAX_IMAGE_SIDE,
            MAX_IMAGE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(smaller.mime, "image/jpeg");
        let read = image::load_from_memory(&smaller.data).unwrap();
        assert_eq!((read.width(), read.height()), (2000, 500));
        assert_eq!(
            crate::util::media::shrink_image(
                Arc::new(b"not a picture".to_vec()),
                "image/png",
                MAX_IMAGE_SIDE,
                MAX_IMAGE_BYTES
            )
            .await,
            None
        );

        // Too many bytes but small enough sides: saved as JPEG at the same size. Random
        // pixels keep the PNG big.
        let mut seed = 1u32;
        let noise = image::RgbImage::from_fn(1800, 1200, |_, _| {
            // xorshift, a simple random number generator.
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        noise.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        assert!(png.len() > MAX_IMAGE_BYTES);
        let smaller = crate::util::media::shrink_image(
            Arc::new(png),
            "image/png",
            MAX_IMAGE_SIDE,
            MAX_IMAGE_BYTES,
        )
        .await
        .unwrap();
        let read = image::load_from_memory(&smaller.data).unwrap();
        assert_eq!((read.width(), read.height()), (1800, 1200));
    }

    #[test]
    fn content_keys_follow_the_bytes() {
        assert_eq!(ContentKey::of(&[1, 2]), ContentKey::of(&[1, 2]));
        assert_ne!(ContentKey::of(&[1, 2]), ContentKey::of(&[2, 1]));
    }

    #[test]
    fn missing_uploads_are_recognised() {
        let error = |status: u16, message: &str| {
            anyhow::Error::new(ApiError {
                provider: "claude",
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                message: message.into(),
            })
        };
        let uploaded = HashMap::from([
            (ContentKey::of(&[1]), "file_a".to_string()),
            (ContentKey::of(&[2]), "file_b".to_string()),
        ]);
        // Named: only that one goes.
        let named = error(404, "File `file_b` not found.");
        assert_eq!(
            missing_files(&named, &uploaded),
            Some(vec!["file_b".into()])
        );
        // Not named: all of them go.
        let mut all = missing_files(&error(400, "A file has expired."), &uploaded).unwrap();
        all.sort();
        assert_eq!(all, ["file_a", "file_b"]);
        // Other errors, or nothing uploaded, change nothing.
        assert_eq!(
            missing_files(&error(400, "max_tokens is too large"), &uploaded),
            None
        );
        assert_eq!(
            missing_files(&error(400, "Container container_1 has expired"), &uploaded),
            None
        );
        assert_eq!(
            missing_files(&error(500, "file not found"), &uploaded),
            None
        );
        assert_eq!(missing_files(&named, &HashMap::new()), None);
    }

    #[test]
    fn upload_expiry_comes_from_the_answer() {
        let at = expires_at(&json!({"expires_at": "2026-11-09T12:00:00Z"}));
        assert_eq!(at.to_rfc3339(), "2026-11-09T12:00:00+00:00");
        // Without it: the lifetime asked for.
        let guessed = expires_at(&json!({"expires_at": null}));
        let days = (guessed - Utc::now()).num_days();
        assert!((29..=30).contains(&days), "{days}");
        assert_eq!(
            ContentKey(255, 3).to_text(),
            "000000000000000000000000000000ff-3"
        );
        // FNV-1a must hash the same forever: the keys are saved.
        assert_eq!(
            ContentKey::of(b"").to_text(),
            "6c62272e07bb014262b821756295c58d-0"
        );
        assert_eq!(
            ContentKey::of(b"a").to_text(),
            "d228cb696f1a8caf78912b704e4a8964-1"
        );
    }

    #[test]
    fn expired_containers_are_recognised() {
        let gone = anyhow::Error::new(ApiError {
            provider: "claude",
            status: reqwest::StatusCode::BAD_REQUEST,
            message: "Container container_1 has expired".into(),
        });
        assert!(container_gone(&gone));
        let other = anyhow::Error::new(ApiError {
            provider: "claude",
            status: reqwest::StatusCode::BAD_REQUEST,
            message: "max_tokens is too large".into(),
        });
        assert!(!container_gone(&other));
        assert!(!container_gone(&anyhow::anyhow!("container")));
    }

    #[test]
    fn non_code_jobs_never_attach_a_cached_container() {
        let claude = client(ClaudeConfig::default());
        claude
            .containers
            .lock()
            .unwrap()
            .insert("discord:1".into(), "container_1".into());
        // Chat uses code execution and gets the cached container.
        let chat = body_of(&claude, &request(), Vec::new());
        assert_eq!(chat["container"]["id"], "container_1");
        // Reflection has code disabled and must not attach the cached container ID.
        let reflection = ChatRequest {
            job: "reflection",
            ..request()
        };
        assert!(
            body_of(&claude, &reflection, Vec::new())
                .get("container")
                .is_none()
        );

        // Same when code_execution is turned off in config.
        let no_code = client(ClaudeConfig {
            code_execution: false,
            ..ClaudeConfig::default()
        });
        no_code
            .containers
            .lock()
            .unwrap()
            .insert("discord:1".into(), "container_1".into());
        assert!(
            body_of(&no_code, &request(), Vec::new())
                .get("container")
                .is_none()
        );
    }

    #[test]
    fn recovery_drops_container_alongside_missing_files() {
        let error = |message: &str| {
            anyhow::Error::new(ApiError {
                provider: "claude",
                status: reqwest::StatusCode::BAD_REQUEST,
                message: message.into(),
            })
        };
        let uploaded = HashMap::from([(ContentKey::of(&[1]), "file_a".to_string())]);

        // Both container and file expired in the same error: both are dropped at once.
        let both = error("Container container_1 has expired and file file_a not found");
        assert_eq!(
            recovery_needed(&both, true, &uploaded, false, false),
            (true, Some(vec!["file_a".into()]))
        );

        // Container expires first, then the retry hits missing files: both recover in order.
        let container_err = error("Container container_1 has expired");
        assert_eq!(
            recovery_needed(&container_err, true, &uploaded, false, false),
            (true, None)
        );
        let file_err = error("File file_a not found");
        assert_eq!(
            recovery_needed(&file_err, false, &uploaded, true, false),
            (false, Some(vec!["file_a".into()]))
        );

        // Neither is retried twice.
        assert_eq!(
            recovery_needed(&both, true, &uploaded, true, true),
            (false, None)
        );
    }

    #[test]
    fn container_cache_caps_at_128_evicting_oldest() {
        let mut cache = ContainerCache::default();
        for i in 0..(MAX_CONTAINERS + 5) {
            cache.insert(format!("k{i}"), format!("c{i}"));
        }
        assert_eq!(cache.by_key.len(), MAX_CONTAINERS);
        for i in 0..5 {
            assert_eq!(cache.get(&format!("k{i}")), None);
        }
        for i in 5..(MAX_CONTAINERS + 5) {
            assert_eq!(cache.get(&format!("k{i}")), Some(format!("c{i}")));
        }
    }

    #[test]
    fn dm_requests_with_search_and_memory_files_are_not_classified_as_guild() {
        let mut dm_req = request();
        dm_req.cache_key = "discord:dm:999".into();
        let dm_turns = vec![Turn {
            role: Role::User,
            parts: vec![
                Part::System("<memory_files>/memories/users/1/about.md</memory_files>".into()),
                Part::Text("hi in dm".into()),
            ],
        }];
        let mut dm_with_search = dm_req;
        dm_with_search.tools.push(ToolDef {
            name: "search_messages",
            description: "",
            parameters: json!({"type": "object"}),
        });
        assert!(!is_guild_request(&dm_with_search, &dm_turns));

        let mut guild_key_req = ChatRequest {
            cache_key: "discord:guild:1:2".into(),
            ..request()
        };
        assert!(is_guild_request(&guild_key_req, &dm_turns));
        guild_key_req.cache_key = "discord:legacy:2".into();
        let guild_turns = vec![Turn {
            role: Role::User,
            parts: vec![
                Part::System(
                    "<vivy_mood>cozy</vivy_mood>\n<memory_files>...</memory_files>".into(),
                ),
                Part::Text("hi in guild".into()),
            ],
        }];
        assert!(is_guild_request(&guild_key_req, &guild_turns));
    }

    #[tokio::test]
    async fn oversized_image_cached_upload_matches_turn_1_jpeg_container_filename() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"id":"file_wide_1"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let mut png_bytes = Vec::new();
        image::RgbImage::new(2100, 50)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        let img = ModelImage::new("image/png", png_bytes);
        let key = ContentKey::of(&img.data);
        let expected_name = image_name(&img);
        assert!(expected_name.ends_with(".jpeg"));

        let claude = Claude::new(
            reqwest::Client::new(),
            "test-key".into(),
            ClaudeConfig::default(),
            None,
        )
        .with_base_url(format!("http://{addr}"));

        // Simulate Turn 1 history::load_part recording the original image file_name (.png)
        // before Claude::upload_part shrinks it to .jpeg.
        let url = "https://cdn.discordapp.com/attachments/1/2/wide.png?ex=1111&is=2222&hm=3333";
        claude
            .record_uploaded_url(url, key.to_bytes(), img.mime, &img.file_name())
            .await;

        let req = ChatRequest {
            system: "sys".into(),
            input: Input::Full(Vec::new()),
            tools: Vec::new(),
            cache_key: "discord:guild:1:2".into(),
            job: "chat",
            answer_now: false,
        };
        let turn1 = vec![Turn {
            role: Role::User,
            parts: vec![Part::Image(img)],
        }];
        let (body1, _) = claude.prepare(&req, &turn1).await;

        // Simulate Turn 2: history emits Part::CachedUpload using cached_upload_for_url.
        let cached = claude
            .cached_upload_for_url("https://cdn.discordapp.com/attachments/1/2/wide.png?ex=4444")
            .await
            .expect("URL cache entry present");
        assert_eq!(cached.name, expected_name);
        let turn2 = vec![Turn {
            role: Role::User,
            parts: vec![Part::CachedUpload {
                key: cached.key,
                url: "https://cdn.discordapp.com/attachments/1/2/wide.png?ex=4444".into(),
                mime: cached.mime,
                name: cached.name,
            }],
        }];
        let (body2, _) = claude.prepare(&req, &turn2).await;

        assert_eq!(
            body1["messages"][0]["content"],
            body2["messages"][0]["content"]
        );
    }
}
