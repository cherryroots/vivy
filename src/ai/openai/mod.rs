//! OpenAI's Responses API, called directly over HTTP.
//!
//! One request per answer: `POST /v1/responses` with `"stream": true`. The reply is a stream
//! of server-sent events (see [`super::sse`]); this file turns the few that matter into
//! [`ChatEvent`]s. OpenAI stores every response (`"store": true`), so a follow-up only sends
//! what's new plus `previous_response_id`.
//!
//! Attached files are uploaded first (`POST /v1/files`). Files the code interpreter takes
//! go into its sandbox, and so do pictures; PDFs, Office files and spreadsheets are also
//! given to the model to read (`input_file`). Small text files are already in the message
//! text.
//!
//! What each response cost is added to [`Spend`] (see `price.rs`). `billing.rs` reads the
//! real bill with an Admin key, and `images.rs` draws pictures with the Image API.
//!
//! API reference: <https://platform.openai.com/docs/api-reference/responses>,
//! file inputs: <https://platform.openai.com/docs/guides/file-inputs>

pub mod billing;
pub mod images;
mod price;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use futures::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, info, warn};

use super::api::{self, error_message};
use super::fallback::ApiError;
use super::spend::Spend;
use super::sse::{SseEvent, SseParser};
use super::{
    Activity, ChatEvent, ChatProvider, ChatRequest, Done, GeneratedFile, Input, Job, ModelFile,
    Part, Role, ToolCall, Turn, job_settings,
};
use crate::util::media::ModelImage;

/// File types the model reads itself when sent as `input_file`: PDFs (text and page images),
/// Word, PowerPoint and Excel (text only; spreadsheets the first 1000 rows). CSV and other
/// text files are left out: the message text already has them when they're small.
const READABLE_FILES: &[&str] = &[
    "pdf", "doc", "docx", "odt", "rtf", "ppt", "pptx", "xls", "xlsx",
];
/// File types the code interpreter takes, from OpenAI's list.
const SANDBOX_FILES: &[&str] = &[
    "c", "cs", "cpp", "java", "py", "js", "ts", "rb", "sh", "php", "css", "html", "md", "txt",
    "tex", "csv", "json", "xml", "xlsx", "doc", "docx", "pdf", "pptx", "jpeg", "jpg", "gif", "png",
    "tar", "zip", "pkl",
];
/// OpenAI reads at most this many bytes of `input_file`s in one request.
const MAX_READABLE_BYTES: usize = 50 * 1024 * 1024;
/// Uploaded files are deleted by OpenAI after 30 days (the longest it allows). Replies
/// continue from stored responses that point at the file, so it has to outlive the chat.
const FILE_LIFETIME_SECS: u64 = 30 * 24 * 60 * 60;
/// Waits before retrying when OpenAI is busy or rate limited.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(6)];

/// The file's extension in lowercase, like `"pdf"`. Empty when it has none.
fn extension(file: &ModelFile) -> String {
    file.name
        .rsplit_once('.')
        .map_or(String::new(), |(_, ext)| ext.to_ascii_lowercase())
}

fn is_readable(file: &ModelFile) -> bool {
    READABLE_FILES.contains(&extension(file).as_str())
}

fn fits_sandbox(file: &ModelFile) -> bool {
    SANDBOX_FILES.contains(&extension(file).as_str())
}

/// `[ai.openai]` in config.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct OpenAiConfig {
    pub model: String,
    /// "none", "low", "medium", "high" or "xhigh".
    pub reasoning_effort: String,
    /// How long answers are: "low", "medium" or "high".
    pub verbosity: String,
    /// The service tier of chat answers ("fast" costs twice as much). Leave out for the
    /// account's default. Other jobs use the default, or "flex" (half price, slower) when
    /// their settings have `batch`.
    pub service_tier: Option<String>,
    /// USD a month for everything on the OpenAI key (chat and pictures); the log channel
    /// gets a warning at 80% and 100%. 0 turns that off.
    pub monthly_budget: f64,
    /// With `OPENAI_ADMIN_KEY` in `.env`, read OpenAI's bill hourly and use it in place of
    /// the estimate.
    pub billed_spend: bool,
    /// Show on the status message how much input came from the prompt cache this month.
    pub show_cache_hits: bool,
    /// Show on the status message what each job (chat, drawing, ...) cost this month.
    pub show_job_costs: bool,
    /// Settings per job, like `[ai.openai.jobs.mood]` (see [`Job`]).
    pub jobs: HashMap<String, Job>,
}

impl Default for OpenAiConfig {
    /// voltgpt's settings.
    fn default() -> Self {
        OpenAiConfig {
            model: "gpt-6.1-sol".to_string(),
            reasoning_effort: "medium".to_string(),
            verbosity: "low".to_string(),
            service_tier: None,
            monthly_budget: 25.0,
            billed_spend: true,
            show_cache_hits: true,
            show_job_costs: true,
            jobs: HashMap::new(),
        }
    }
}

/// Maximum number of pixel dimensions / bytes before inline OpenAI images are shrunk.
const MAX_IMAGE_SIDE: u32 = 2000;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const PARALLEL_UPLOADS: usize = 4;
const MAX_UPLOAD_CACHE: usize = 256;
/// Reuse cached OpenAI `file_id`s up to 29 days (30-day Files API retention minus 1-day
/// safety margin).
const UPLOAD_CACHE_TTL: TimeDelta = TimeDelta::days(29);

#[derive(Default)]
struct UploadCache {
    entries: HashMap<[u8; 32], (String, DateTime<Utc>)>,
    order: VecDeque<[u8; 32]>,
}

impl UploadCache {
    fn get(&self, key: &[u8; 32], now: DateTime<Utc>) -> Option<String> {
        let (id, expires_at) = self.entries.get(key)?;
        (now < *expires_at).then(|| id.clone())
    }

    fn insert(&mut self, key: [u8; 32], id: String, expires_at: DateTime<Utc>) {
        if self.entries.insert(key, (id, expires_at)).is_some() {
            self.order.retain(|k| k != &key);
            self.order.push_back(key);
            return;
        }
        self.order.push_back(key);
        while self.entries.len() > MAX_UPLOAD_CACHE {
            if let Some(oldest) = self.order.pop_front() {
                if oldest != key {
                    self.entries.remove(&oldest);
                }
            } else {
                break;
            }
        }
    }

    fn remove_ids(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        self.entries.retain(|_, (id, _)| !ids.contains(id));
        self.order.retain(|k| self.entries.contains_key(k));
    }
}

struct PreparedImage {
    image: ModelImage,
    data_url: String,
}

pub struct OpenAi {
    http: reqwest::Client,
    token: String,
    /// Ends in `/v1`.
    base_url: String,
    config: OpenAiConfig,
    /// Where what each response cost is added up; `None` in tests.
    spend: Option<Spend>,
    /// Bounded content-hash cache for Files API uploads within this process.
    upload_cache: Mutex<UploadCache>,
}

impl OpenAi {
    /// `base` is `OPENAI_BASE` from `.env`, for OpenAI-compatible endpoints. `/v1` is added
    /// when it's missing, like voltgpt did.
    pub fn new(
        http: reqwest::Client,
        token: String,
        base: Option<&str>,
        config: OpenAiConfig,
        spend: Option<Spend>,
    ) -> OpenAi {
        let mut base_url = base
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "https://api.openai.com".to_string());
        if !base_url.ends_with("/v1") {
            base_url.push_str("/v1");
        }
        OpenAi {
            http,
            token,
            base_url,
            config,
            spend,
            upload_cache: Mutex::new(UploadCache::default()),
        }
    }

    /// The JSON body of a request. `uploads` has the file ID of each attached file and
    /// picture in the order they appear (see [`OpenAi::upload_files`]).
    #[cfg(test)]
    fn request_body(&self, request: &ChatRequest, uploads: &[Option<String>]) -> Value {
        self.request_body_with_prepared(request, uploads, &HashMap::new())
    }

    fn request_body_with_prepared(
        &self,
        request: &ChatRequest,
        uploads: &[Option<String>],
        prepared: &HashMap<usize, PreparedImage>,
    ) -> Value {
        let turns = match &request.input {
            Input::Full(turns) => turns,
            Input::After { new, .. } => new,
        };
        let job = job_settings(&self.config.jobs, request.job, None);
        let code = job.code.unwrap_or(true);
        let input = input_items_with_prepared(turns, uploads, code, prepared);
        let previous = match &request.input {
            Input::Full(_) => None,
            Input::After { continuation, .. } => Some(continuation),
        };

        // Files the code interpreter takes are copied into its sandbox, and so are pictures
        // (only uploaded when it takes them).
        let files_and_pictures = turns
            .iter()
            .flat_map(|t| &t.parts)
            .filter(|p| matches!(p, Part::File(_) | Part::Image(_)));
        let file_ids: Vec<&String> = files_and_pictures
            .zip(uploads)
            .filter(|(part, _)| match part {
                Part::File(file) => fits_sandbox(file),
                _ => true,
            })
            .filter_map(|(_, id)| id.as_ref())
            .collect();
        let mut container = json!({"type": "auto"});
        if !file_ids.is_empty() {
            container["file_ids"] = json!(file_ids);
        }
        let mut tools = Vec::new();
        if job.web.unwrap_or(true) {
            tools.push(json!({"type": "web_search"}));
        }
        if code {
            tools.push(json!({"type": "code_interpreter", "container": container}));
        }
        tools.extend(request.tools.iter().map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "strict": false,
            })
        }));

        let mut body = json!({
            "model": job.model.as_deref().unwrap_or(&self.config.model),
            "instructions": request.system,
            "input": input,
            "tools": tools,
            "tool_choice": if request.answer_now { "none" } else { "auto" },
            "parallel_tool_calls": true,
            "reasoning": {"effort": job.effort.as_deref().unwrap_or(&self.config.reasoning_effort)},
            "text": {"verbosity": self.config.verbosity},
            "truncation": "auto",
            "store": true,
            "stream": true,
            "prompt_cache_key": prompt_cache_key(request),
        });
        if let Some(previous) = previous {
            body["previous_response_id"] = json!(previous);
        }
        if let Some(tier) = self.tier(request.job) {
            body["service_tier"] = json!(tier);
        }
        body
    }

    /// The service tier `job` asks for: the configured one for chat answers, "flex" for a
    /// job with `batch` (half price, slower), the account's default for everything else.
    fn tier(&self, job: &str) -> Option<String> {
        if job == "chat" {
            return self.config.service_tier.clone();
        }
        let batch = job_settings(&self.config.jobs, job, None).batch == Some(true);
        batch.then(|| "flex".to_string())
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.token)
    }

    /// Posts a Responses request, retrying a couple of times when OpenAI is busy.
    async fn responses(&self, body: &Value) -> anyhow::Result<reqwest::Response> {
        let request = || self.post("/responses").json(body);
        let response = api::send_retrying("OpenAI", request, &[429, 500, 502, 503], &RETRY_WAITS)
            .await
            .context("couldn't reach OpenAI")?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let text = response.text().await.unwrap_or_default();
        Err(ApiError {
            provider: "openai",
            status,
            message: error_message(&text),
        }
        .into())
    }

    /// Uploads a file with the Files API and returns its ID.
    async fn upload(&self, file: &ModelFile) -> anyhow::Result<String> {
        use reqwest::multipart::{Form, Part as FormPart};

        let data = FormPart::bytes((*file.data).clone())
            .file_name(file.name.clone())
            .mime_str(&file.mime)?;
        let form = Form::new()
            .text("purpose", "user_data")
            .text("expires_after[anchor]", "created_at")
            .text("expires_after[seconds]", FILE_LIFETIME_SECS.to_string())
            .part("file", data);
        let response = self
            .post("/files")
            .multipart(form)
            .send()
            .await
            .context("couldn't reach OpenAI")?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("OpenAI answered {status}: {}", error_message(&body));
        }
        let body: Value = response.json().await?;
        body["id"]
            .as_str()
            .map(str::to_string)
            .context("OpenAI's upload answer has no file ID")
    }

    /// Downscales oversized images and encodes `data:` URLs (> 64 KiB off-thread via
    /// `spawn_blocking`) once before uploading and building the request JSON.
    async fn prepare_images(turns: &[Turn]) -> HashMap<usize, PreparedImage> {
        let mut unique: Vec<(usize, ModelImage)> = Vec::new();
        for part in turns.iter().flat_map(|t| &t.parts) {
            match part {
                Part::Image(image) => {
                    let key = Arc::as_ptr(&image.data) as usize;
                    if !unique.iter().any(|(k, _)| *k == key) {
                        unique.push((key, image.clone()));
                    }
                }
                Part::ToolResult { images, .. } => {
                    for image in images {
                        let key = Arc::as_ptr(&image.data) as usize;
                        if !unique.iter().any(|(k, _)| *k == key) {
                            unique.push((key, image.clone()));
                        }
                    }
                }
                _ => {}
            }
        }
        if unique.is_empty() {
            return HashMap::new();
        }
        let sem = Semaphore::new(PARALLEL_UPLOADS);
        let prepared_entries = join_all(unique.into_iter().map(|(key, image)| {
            let sem = &sem;
            async move {
                let _permit = sem.acquire().await.ok();
                let shrunk = crate::util::media::shrink_image(
                    image.data.clone(),
                    image.mime,
                    MAX_IMAGE_SIDE,
                    MAX_IMAGE_BYTES,
                )
                .await
                .unwrap_or(image);
                let data_url = shrunk.data_url_async().await;
                (
                    key,
                    PreparedImage {
                        image: shrunk,
                        data_url,
                    },
                )
            }
        }))
        .await;
        prepared_entries.into_iter().collect()
    }

    /// Uploads every file in the request that the model or the code interpreter can use,
    /// and, when the job has the code interpreter, every picture it takes, concurrently in
    /// bounded batches while preserving order. Other files and pictures, and ones that fail
    /// to upload, are `None`.
    async fn upload_files(
        &self,
        request: &ChatRequest,
        prepared: &HashMap<usize, PreparedImage>,
    ) -> Vec<Option<String>> {
        let turns = match &request.input {
            Input::Full(turns) => turns,
            Input::After { new, .. } => new,
        };
        let code = job_settings(&self.config.jobs, request.job, None)
            .code
            .unwrap_or(true);
        let jobs: Vec<Option<ModelFile>> = turns
            .iter()
            .flat_map(|t| &t.parts)
            .filter(|p| matches!(p, Part::File(_) | Part::Image(_)))
            .map(|part| match part {
                Part::File(file) if is_readable(file) || (code && fits_sandbox(file)) => {
                    Some(file.clone())
                }
                Part::Image(image) if code => {
                    let image = prepared
                        .get(&(Arc::as_ptr(&image.data) as usize))
                        .map_or(image, |p| &p.image);
                    picture_file(image)
                }
                _ => None,
            })
            .collect();
        let sem = Semaphore::new(PARALLEL_UPLOADS);
        join_all(jobs.into_iter().map(|maybe_file| {
            let sem = &sem;
            async move {
                match maybe_file {
                    Some(file) => {
                        let _permit = sem.acquire().await.ok();
                        self.try_upload(&file).await
                    }
                    None => None,
                }
            }
        }))
        .await
    }

    /// [`OpenAi::upload`], checking the content-hash cache first and logging any failure.
    async fn try_upload(&self, file: &ModelFile) -> Option<String> {
        let key = super::cached_media_key(&file.data);
        let now = Utc::now();
        if let Some(cached) = self.upload_cache.lock().unwrap().get(&key, now) {
            return Some(cached);
        }
        match self.upload(file).await {
            Ok(id) => {
                self.upload_cache
                    .lock()
                    .unwrap()
                    .insert(key, id.clone(), now + UPLOAD_CACHE_TTL);
                Some(id)
            }
            Err(err) => {
                warn!("couldn't upload {} to OpenAI: {err:#}", file.name);
                None
            }
        }
    }
}

/// A picture as a file for the code interpreter's sandbox, when the sandbox takes its type.
fn picture_file(image: &ModelImage) -> Option<ModelFile> {
    let file = ModelFile {
        name: image.file_name(),
        mime: image.mime.to_string(),
        data: image.data.clone(),
    };
    fits_sandbox(&file).then_some(file)
}

/// How one attached file is sent: the file to read, and a note saying where it is.
/// `readable_bytes` counts the `input_file` bytes so far, to stay under OpenAI's limit.
fn file_content(
    file: &ModelFile,
    upload: Option<&str>,
    code: bool,
    readable_bytes: &mut usize,
) -> Vec<Value> {
    let name = &file.name;
    let in_sandbox = code && fits_sandbox(file);
    let Some(file_id) = upload else {
        let text = if is_readable(file) || in_sandbox {
            format!("[{name} is attached, but it couldn't be uploaded]")
        } else {
            format!("[{name} is attached, but you can't open this kind of file here]")
        };
        return vec![json!({"type": "input_text", "text": text})];
    };
    let mut content = Vec::new();
    if is_readable(file) && *readable_bytes + file.data.len() <= MAX_READABLE_BYTES {
        *readable_bytes += file.data.len();
        content.push(json!({"type": "input_file", "file_id": file_id}));
    }
    if in_sandbox {
        content.push(json!({
            "type": "input_text",
            "text": format!("[{name} is in the code interpreter's /mnt/data folder]"),
        }));
    }
    content
}

/// Turns become the API's input items. Tool results are items of their own. `uploads` is
/// what [`OpenAi::upload_files`] returned for the same turns.
#[cfg(test)]
fn input_items(turns: &[Turn], uploads: &[Option<String>], code: bool) -> Vec<Value> {
    input_items_with_prepared(turns, uploads, code, &HashMap::new())
}

fn input_items_with_prepared(
    turns: &[Turn],
    uploads: &[Option<String>],
    code: bool,
    prepared: &HashMap<usize, PreparedImage>,
) -> Vec<Value> {
    let mut uploads = uploads.iter();
    let mut readable_bytes = 0;
    let mut items = Vec::new();
    for turn in turns {
        let mut content = Vec::new();
        for part in &turn.parts {
            match (part, turn.role) {
                (Part::Text(text) | Part::System(text), Role::User) => {
                    content.push(json!({"type": "input_text", "text": text}));
                }
                (Part::Text(text) | Part::System(text), Role::Assistant) => {
                    content.push(json!({"type": "output_text", "text": text}));
                }
                (Part::Image(image), _) => {
                    let prep = prepared.get(&(Arc::as_ptr(&image.data) as usize));
                    let effective_image = prep.map_or(image, |p| &p.image);
                    let image_url = prep.map_or_else(|| image.data_url(), |p| p.data_url.clone());
                    content.push(json!({
                        "type": "input_image",
                        "image_url": image_url,
                        "detail": "auto",
                    }));
                    if let Some(Some(_)) = uploads.next() {
                        content.push(json!({
                            "type": "input_text",
                            "text": format!(
                                "[The picture above is in the code interpreter's /mnt/data folder as {}]",
                                effective_image.file_name()
                            ),
                        }));
                    }
                }
                (Part::File(file), _) => {
                    let upload = uploads.next().and_then(|id| id.as_deref());
                    content.extend(file_content(file, upload, code, &mut readable_bytes));
                }
                (Part::CachedUpload { name, .. }, _) => {
                    content.push(json!({
                        "type": "input_text",
                        "text": format!("[{name} is attached]"),
                    }));
                }
                (
                    // Files only go to a provider that opens them (Gemini).
                    Part::ToolResult {
                        call_id,
                        output,
                        images,
                        ..
                    },
                    _,
                ) => items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": tool_output_with_prepared(output, images, prepared),
                })),
                // OpenAI remembers its own answers; the turn's text is enough.
                (Part::Native { .. }, _) => {}
                // OpenAI reads videos as frame grids and can't hear audio; these are only made for Gemini.
                (Part::Video(_) | Part::YouTube(_) | Part::Audio(_), _) => {}
            }
        }
        if !content.is_empty() {
            let role = match turn.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            items.push(json!({"type": "message", "role": role, "content": content}));
        }
    }
    items
}

/// A tool's answer: plain text, or a list of the text and its pictures.
#[cfg(test)]
fn tool_output(output: &str, images: &[ModelImage]) -> Value {
    tool_output_with_prepared(output, images, &HashMap::new())
}

fn tool_output_with_prepared(
    output: &str,
    images: &[ModelImage],
    prepared: &HashMap<usize, PreparedImage>,
) -> Value {
    if images.is_empty() {
        return json!(output);
    }
    let mut content = vec![json!({"type": "input_text", "text": output})];
    for image in images {
        let image_url = prepared
            .get(&(Arc::as_ptr(&image.data) as usize))
            .map_or_else(|| image.data_url(), |p| p.data_url.clone());
        content.push(json!({
            "type": "input_image",
            "image_url": image_url,
            "detail": "auto",
        }));
    }
    Value::Array(content)
}

/// Turns one streamed event into a [`ChatEvent`], or `None` for the many we don't need.
fn parse_event(event: &SseEvent, effective_model: &str) -> anyhow::Result<Option<ChatEvent>> {
    let data: Value = serde_json::from_str(&event.data).context("OpenAI sent invalid JSON")?;
    let kind = data["type"].as_str().unwrap_or_default();
    let text = |key: &str| data[key].as_str().unwrap_or_default().to_string();
    Ok(match kind {
        "response.output_text.delta" | "response.refusal.delta" => {
            Some(ChatEvent::TextDelta(text("delta")))
        }
        "response.output_item.added" => match data["item"]["type"].as_str() {
            Some("reasoning") => Some(ChatEvent::Activity(Activity::Thinking)),
            Some("web_search_call") => Some(ChatEvent::Activity(Activity::SearchingWeb)),
            Some("code_interpreter_call") => Some(ChatEvent::Activity(Activity::RunningCode)),
            Some("message") => Some(ChatEvent::Activity(Activity::Writing)),
            _ => None,
        },
        // OpenAI says what a web search looked for only once it's done.
        "response.output_item.done" => data["item"]["action"]["query"]
            .as_str()
            .filter(|_| data["item"]["type"] == "web_search_call")
            .map(|query| ChatEvent::Activity(Activity::Searching(query.to_string()))),
        // "incomplete" means it stopped early (for example at the output limit); what it
        // wrote so far is still the answer.
        "response.completed" | "response.incomplete" => Some(ChatEvent::Done(parse_done(
            &data["response"],
            effective_model,
        ))),
        "response.failed" => return Err(stream_error(&data["response"]["error"]).into()),
        "error" => return Err(stream_error(&data).into()),
        _ => None,
    })
}

/// Reads the finished response: its ID, the tools it wants run, and the files it made.
/// Incomplete responses (for example cut off at the output limit) skip `function_call`s
/// so truncated tool calls aren't executed.
fn parse_done(response: &Value, effective_model: &str) -> Done {
    let output = response["output"].as_array().cloned().unwrap_or_default();
    let complete = response["status"].as_str() != Some("incomplete");
    let model = response["model"]
        .as_str()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .or_else(|| (!effective_model.is_empty()).then(|| effective_model.to_string()));
    let mut done = Done {
        continuation: response["id"].as_str().map(str::to_string),
        native: Value::Array(output.clone()),
        model,
        ..Done::default()
    };
    for item in &output {
        match item["type"].as_str() {
            Some("function_call") if complete && item["status"].as_str() != Some("incomplete") => {
                let arguments = item["arguments"].as_str().unwrap_or("{}");
                done.tool_calls.push(ToolCall {
                    id: item["call_id"].as_str().unwrap_or_default().to_string(),
                    name: item["name"].as_str().unwrap_or_default().to_string(),
                    // Bad JSON from the model reaches the tool as a string, which then
                    // reports a clear error back to the model.
                    args: serde_json::from_str(arguments)
                        .unwrap_or_else(|_| Value::String(arguments.to_string())),
                });
            }
            Some("message") => {
                let annotations = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|c| c["annotations"].as_array().cloned().unwrap_or_default());
                for annotation in annotations {
                    if annotation["type"] != "container_file_citation" {
                        continue;
                    }
                    let (Some(container), Some(file)) = (
                        annotation["container_id"].as_str(),
                        annotation["file_id"].as_str(),
                    ) else {
                        continue;
                    };
                    let file = GeneratedFile {
                        location: format!("{container}/{file}"),
                        filename: annotation["filename"].as_str().unwrap_or(file).to_string(),
                    };
                    if !done.files.contains(&file) {
                        done.files.push(file);
                    }
                }
            }
            _ => {}
        }
    }
    done
}

/// An error that came in the stream, as an [`ApiError`] with the status the same error
/// has as an HTTP answer, so the fallback reads it the same way.
fn stream_error(error: &Value) -> ApiError {
    let status = match error["code"].as_str() {
        Some("server_error") => 500,
        Some("rate_limit_exceeded" | "insufficient_quota") => 429,
        _ => 400,
    };
    ApiError {
        provider: "openai",
        status: reqwest::StatusCode::from_u16(status).unwrap_or_default(),
        message: error["message"]
            .as_str()
            .unwrap_or("no reason given")
            .to_string(),
    }
}

/// Adds what the finished response in `event` cost to [`Spend`].
async fn add_spend(spend: &Spend, job: &'static str, event: &SseEvent, tier: Option<&str>) {
    let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
        return;
    };
    let used = price::chat_cost(&data["response"], tier);
    debug!(
        "OpenAI used {} input tokens ({} read from cache) and cost ${:.4}",
        used.input + used.cache_read,
        used.cache_read,
        used.usd
    );
    spend.add(job, used).await;
}

/// Drops `"service_tier"` from `body` when a flex request failed with an error worth
/// retrying on the standard tier, returning `true` if the caller should retry.
fn fallback_from_flex(body: &mut Value, err: &anyhow::Error) -> bool {
    if body["service_tier"] == "flex" && super::fallback::retry_without_flex(err) {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("service_tier");
        }
        true
    } else {
        false
    }
}

/// The service tier actually sent in `body` (`None` after a flex-to-standard fallback).
fn sent_tier(body: &Value) -> Option<String> {
    body["service_tier"].as_str().map(str::to_string)
}

/// Whether an OpenAI API failure indicates an expired or missing cached `file_id`.
fn is_invalid_file_error(err: &anyhow::Error) -> bool {
    let Some(api) = err.downcast_ref::<ApiError>() else {
        return false;
    };
    if !matches!(
        api.status,
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::NOT_FOUND
    ) {
        return false;
    }
    let msg = api.message.to_lowercase();
    msg.contains("file")
        && [
            "not found",
            "no such file",
            "expired",
            "invalid",
            "does not exist",
        ]
        .iter()
        .any(|needle| msg.contains(needle))
}

#[async_trait]
impl ChatProvider for OpenAi {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    async fn stream(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
        let turns = match &request.input {
            Input::Full(turns) => turns,
            Input::After { new, .. } => new,
        };
        let prepared = Self::prepare_images(turns).await;
        let mut uploads = self.upload_files(&request, &prepared).await;
        let mut body = self.request_body_with_prepared(&request, &uploads, &prepared);
        let mut retried_files = false;
        let mut retried_flex = false;
        let mut response = loop {
            match self.responses(&body).await {
                Ok(ok) => break ok,
                Err(err)
                    if !retried_files
                        && uploads.iter().any(Option::is_some)
                        && is_invalid_file_error(&err) =>
                {
                    let used_ids: Vec<String> = uploads.iter().flatten().cloned().collect();
                    info!(
                        "OpenAI rejected {} cached upload(s), re-uploading once: {err:#}",
                        used_ids.len()
                    );
                    self.upload_cache.lock().unwrap().remove_ids(&used_ids);
                    uploads = self.upload_files(&request, &prepared).await;
                    body = self.request_body_with_prepared(&request, &uploads, &prepared);
                    if retried_flex && let Some(obj) = body.as_object_mut() {
                        obj.remove("service_tier");
                    }
                    retried_files = true;
                }
                // Flex has no room right now (or doesn't take this model): the normal tier.
                // Info, not a warning: if that fails too, the job's own warning says so.
                Err(err) if !retried_flex && fallback_from_flex(&mut body, &err) => {
                    info!("OpenAI's flex tier failed, asking on the default tier: {err:#}");
                    retried_flex = true;
                }
                Err(err) => return Err(err),
            }
        };

        let (sender, receiver) = mpsc::channel(64);
        let spend = self.spend.clone().map(|spend| (spend, request.job));
        // Price using the tier that actually answered (None if flex fell back to standard).
        let tier = sent_tier(&body);
        let effective_model = body["model"]
            .as_str()
            .unwrap_or(&self.config.model)
            .to_string();
        tokio::spawn(async move {
            let mut parser = SseParser::default();
            loop {
                let chunk = match response.chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break,
                    // Also a stream that sent nothing for a while (the HTTP client's read
                    // timeout, see main.rs), which the fallback counts as down.
                    Err(err) => {
                        let err = anyhow::Error::new(err).context("reading OpenAI's answer failed");
                        let _ = sender.send(Err(err)).await;
                        return;
                    }
                };
                let events = match parser.push(&chunk) {
                    Ok(events) => events,
                    Err(err) => {
                        let _ = sender.send(Err(err)).await;
                        return;
                    }
                };
                for event in events {
                    let parsed = parse_event(&event, &effective_model);
                    if let (Ok(Some(ChatEvent::Done(_))), Some((spend, job))) = (&parsed, &spend) {
                        add_spend(spend, job, &event, tier.as_deref()).await;
                    }
                    let finished = matches!(parsed, Ok(Some(ChatEvent::Done(_))) | Err(_));
                    if let Some(parsed) = parsed.transpose()
                        && sender.send(parsed).await.is_err()
                    {
                        // The receiver is gone (the answer was stopped): stop reading.
                        return;
                    }
                    if finished {
                        return;
                    }
                }
            }
            let _ = sender
                .send(Err(anyhow::anyhow!(
                    "OpenAI's stream ended before the answer did"
                )))
                .await;
        });
        Ok(receiver)
    }

    async fn download_file(&self, file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
        let (container, file_id) = file.location.split_once('/').context("bad file location")?;
        let response = self
            .http
            .get(format!(
                "{}/containers/{container}/files/{file_id}/content",
                self.base_url
            ))
            .bearer_auth(&self.token)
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
}

/// OpenAI's routing key for the prompt cache. Chat answers share `"vivy:chat"` across
/// channels, chime-ins share `"vivy:chime"` (different prompt/tool surface so they don't
/// collide with chat's prefix cache), and other jobs use `request.cache_key`.
fn prompt_cache_key(request: &ChatRequest) -> String {
    match request.job {
        "chat" => "vivy:chat".to_string(),
        "chime" => "vivy:chime".to_string(),
        _ => request.cache_key.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::ToolDef;
    use crate::util::media::ModelImage;
    use std::sync::Arc;

    fn client() -> OpenAi {
        OpenAi::new(
            reqwest::Client::new(),
            "key".into(),
            None,
            OpenAiConfig::default(),
            None,
        )
    }

    #[test]
    fn base_url_gets_v1() {
        let base = |b: Option<&str>| {
            OpenAi::new(
                reqwest::Client::new(),
                String::new(),
                b,
                OpenAiConfig::default(),
                None,
            )
            .base_url
        };
        assert_eq!(base(None), "https://api.openai.com/v1");
        assert_eq!(base(Some("http://local:8080/")), "http://local:8080/v1");
        assert_eq!(base(Some("http://local/v1")), "http://local/v1");
    }

    #[test]
    fn request_body() {
        let request = ChatRequest {
            system: "Be nice.".into(),
            input: Input::After {
                continuation: "resp_1".into(),
                new: vec![
                    Turn {
                        role: Role::User,
                        parts: vec![
                            Part::Text("look".into()),
                            Part::Image(ModelImage::new("image/png", vec![1])),
                        ],
                    },
                    Turn {
                        role: Role::User,
                        parts: vec![Part::ToolResult {
                            call_id: "call_1".into(),
                            output: "12:00".into(),
                            images: Vec::new(),
                            files: Vec::new(),
                        }],
                    },
                ],
            },
            tools: vec![ToolDef {
                name: "get_time",
                description: "Time.",
                parameters: json!({"type": "object", "properties": {}}),
            }],
            cache_key: "discord:1".into(),
            job: "chat",
            answer_now: false,
        };
        let body = client().request_body(&request, &[]);
        assert_eq!(body["previous_response_id"], "resp_1");
        assert_eq!(body["instructions"], "Be nice.");
        assert!(body.get("service_tier").is_none());
        assert_eq!(body["prompt_cache_key"], "vivy:chat");

        let fast = OpenAi::new(
            reqwest::Client::new(),
            "key".into(),
            None,
            OpenAiConfig {
                service_tier: Some("fast".into()),
                ..OpenAiConfig::default()
            },
            None,
        );
        assert_eq!(fast.request_body(&request, &[])["service_tier"], "fast");
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AQ==", "detail": "auto"},
                ]},
                {"type": "function_call_output", "call_id": "call_1", "output": "12:00"},
            ])
        );
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[2]["name"], "get_time");

        // A chime-in uses its own prompt_cache_key ("vivy:chime") separated from "vivy:chat".
        let chime = ChatRequest {
            system: "Be nice.".into(),
            input: Input::Full(Vec::new()),
            tools: Vec::new(),
            cache_key: "discord:1".into(),
            job: "chime",
            answer_now: false,
        };
        let chime_body = client().request_body(&chime, &[]);
        assert_eq!(chime_body["prompt_cache_key"], "vivy:chime");

        // A mood check waits for the flex tier, and gets only the tools it needs.
        let mood = ChatRequest {
            job: "mood",
            answer_now: false,
            ..request
        };
        let body = client().request_body(&mood, &[]);
        assert_eq!(body["service_tier"], "flex");
        assert_eq!(body["prompt_cache_key"], "discord:1");
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn tool_results_can_carry_pictures() {
        let picture = ModelImage::new("image/png", vec![1]);
        assert_eq!(tool_output("12:00", &[]), json!("12:00"));
        assert_eq!(
            tool_output("Cherry's picture.", &[picture]),
            json!([
                {"type": "input_text", "text": "Cherry's picture."},
                {"type": "input_image", "image_url": "data:image/png;base64,AQ==", "detail": "auto"},
            ])
        );
    }

    #[test]
    fn files_go_to_the_model_and_the_code_interpreter() {
        let file = |name: &str, mime: &str| {
            Part::File(ModelFile {
                name: name.into(),
                mime: mime.into(),
                data: Arc::new(b"data".to_vec()),
            })
        };
        let picture = |mime| ModelImage::new(mime, vec![1]);
        // The sandbox doesn't take WebP pictures; they're only looked at.
        assert!(picture_file(&picture("image/webp")).is_none());
        let request = ChatRequest {
            system: String::new(),
            input: Input::Full(vec![Turn {
                role: Role::User,
                parts: vec![
                    Part::Text("what's in these?".into()),
                    Part::Image(picture("image/png")),
                    file("report.pdf", "application/pdf"),
                    file("slides.odt", "application/vnd.oasis.opendocument.text"),
                    file("data.zip", "application/zip"),
                    file("song.mp3", "audio/mpeg"),
                    file("broken.pdf", "application/pdf"),
                    Part::Image(picture("image/webp")),
                ],
            }]),
            tools: Vec::new(),
            cache_key: String::new(),
            job: "chat",
            answer_now: false,
        };
        let uploads = [
            Some("file-0".to_string()),
            Some("file-1".to_string()),
            Some("file-2".to_string()),
            Some("file-3".to_string()),
            None,
            None,
            None,
        ];
        let body = client().request_body(&request, &uploads);
        let text = |text: &str| json!({"type": "input_text", "text": text});
        assert_eq!(
            body["input"][0]["content"],
            json!([
                text("what's in these?"),
                {"type": "input_image", "image_url": "data:image/png;base64,AQ==", "detail": "auto"},
                text("[The picture above is in the code interpreter's /mnt/data folder as image-040c5b8c.png]"),
                {"type": "input_file", "file_id": "file-1"},
                text("[report.pdf is in the code interpreter's /mnt/data folder]"),
                {"type": "input_file", "file_id": "file-2"},
                text("[data.zip is in the code interpreter's /mnt/data folder]"),
                text("[song.mp3 is attached, but you can't open this kind of file here]"),
                text("[broken.pdf is attached, but it couldn't be uploaded]"),
                {"type": "input_image", "image_url": "data:image/webp;base64,AQ==", "detail": "auto"},
            ])
        );
        // The .odt is read, but the code interpreter doesn't take it.
        assert_eq!(
            body["tools"][1]["container"],
            json!({"type": "auto", "file_ids": ["file-0", "file-1", "file-3"]})
        );
    }

    #[tokio::test]
    async fn uploads_a_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            // Read until the multipart body's closing boundary arrives.
            while !String::from_utf8_lossy(&request).trim_end().ends_with("--") {
                let n = socket.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..n]);
            }
            let body = r#"{"id": "file-abc"}"#;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request).to_string()
        });

        let openai = OpenAi::new(
            reqwest::Client::new(),
            "key".into(),
            Some(&base),
            OpenAiConfig::default(),
            None,
        );
        let file = ModelFile {
            name: "data.csv".into(),
            mime: "text/csv".into(),
            data: Arc::new(b"a,b\n1,2".to_vec()),
        };
        assert_eq!(openai.upload(&file).await.unwrap(), "file-abc");
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /v1/files "), "{request}");
        assert!(request.contains("name=\"purpose\"\r\n\r\nuser_data"));
        assert!(request.contains("name=\"expires_after[seconds]\"\r\n\r\n2592000"));
        assert!(request.contains("filename=\"data.csv\""));
        assert!(request.contains("a,b\n1,2"));
    }

    fn event(data: Value) -> anyhow::Result<Option<ChatEvent>> {
        parse_event(
            &SseEvent {
                event: None,
                data: data.to_string(),
            },
            "gpt-6.1-sol",
        )
    }

    #[test]
    fn parses_stream_events() {
        assert_eq!(
            event(json!({"type": "response.output_text.delta", "delta": "Hi"})).unwrap(),
            Some(ChatEvent::TextDelta("Hi".into()))
        );
        assert_eq!(
            event(
                json!({"type": "response.output_item.added", "item": {"type": "web_search_call"}})
            )
            .unwrap(),
            Some(ChatEvent::Activity(Activity::SearchingWeb))
        );
        assert_eq!(
            event(json!({"type": "response.output_item.done", "item": {"type": "web_search_call", "action": {"type": "search", "query": "dinos"}}})).unwrap(),
            Some(ChatEvent::Activity(Activity::Searching("dinos".into())))
        );
        assert_eq!(
            event(json!({"type": "response.in_progress"})).unwrap(),
            None
        );
        let err = event(json!({"type": "error", "message": "rate limited"})).unwrap_err();
        assert!(err.to_string().contains("rate limited"));
        let err = event(json!({"type": "response.failed", "response": {"error": {
            "code": "server_error", "message": "The server had an error"}}}))
        .unwrap_err();
        assert_eq!(
            crate::ai::fallback::outage(&err),
            Some(crate::ai::fallback::Outage::Down)
        );
    }

    #[test]
    fn parses_the_finished_response() {
        let response = json!({
            "id": "resp_9",
            "output": [
                {"type": "reasoning", "id": "rs_1"},
                {"type": "function_call", "call_id": "call_1", "name": "get_time", "arguments": "{\"zone\":\"UTC\"}"},
                {"type": "message", "content": [{"type": "output_text", "text": "Here", "annotations": [
                    {"type": "container_file_citation", "container_id": "cntr_1", "file_id": "cfile_1", "filename": "plot.png"},
                    {"type": "container_file_citation", "container_id": "cntr_1", "file_id": "cfile_1", "filename": "plot.png"},
                    {"type": "url_citation", "url": "https://example.com"},
                ]}]},
            ],
        });
        let done = parse_done(&response, "gpt-6.1-sol");
        assert_eq!(done.continuation.as_deref(), Some("resp_9"));
        assert_eq!(done.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(
            done.tool_calls,
            [ToolCall {
                id: "call_1".into(),
                name: "get_time".into(),
                args: json!({"zone": "UTC"}),
            }]
        );
        assert_eq!(
            done.files,
            [GeneratedFile {
                location: "cntr_1/cfile_1".into(),
                filename: "plot.png".into(),
            }]
        );
        assert_eq!(done.native.as_array().unwrap().len(), 3);

        let with_model = json!({
            "id": "resp_10",
            "model": "gpt-6-astra",
            "output": [],
        });
        assert_eq!(
            parse_done(&with_model, "gpt-6.1-sol").model.as_deref(),
            Some("gpt-6-astra")
        );
    }

    #[test]
    fn incomplete_response_drops_truncated_function_calls() {
        let response = json!({
            "id": "resp_inc",
            "status": "incomplete",
            "output": [
                {"type": "function_call", "call_id": "call_1", "name": "memory", "arguments": "{\"path\": \"/mem"},
                {"type": "message", "content": [{"type": "output_text", "text": "partial"}]},
            ],
        });
        let done = parse_done(&response, "gpt-6.1-sol");
        assert_eq!(done.continuation.as_deref(), Some("resp_inc"));
        assert!(done.tool_calls.is_empty());

        // An individual incomplete function_call item is also skipped.
        let item_incomplete = json!({
            "id": "resp_part",
            "status": "completed",
            "output": [
                {"type": "function_call", "status": "incomplete", "call_id": "call_1", "name": "memory", "arguments": "{"},
                {"type": "function_call", "status": "completed", "call_id": "call_2", "name": "get_time", "arguments": "{}"},
            ],
        });
        let done = parse_done(&item_incomplete, "gpt-6.1-sol");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "call_2");
    }

    #[tokio::test]
    async fn non_code_job_skips_uploading_sandbox_only_files() {
        let zip = ModelFile {
            name: "data.zip".into(),
            mime: "application/zip".into(),
            data: Arc::new(b"zipbytes".to_vec()),
        };
        let pdf = ModelFile {
            name: "report.pdf".into(),
            mime: "application/pdf".into(),
            data: Arc::new(b"pdfbytes".to_vec()),
        };
        // Mood has code = false; uploading data.zip would fail against the invalid base URL
        // if attempted, so returning [None] without error proves no upload ran.
        let openai = OpenAi::new(
            reqwest::Client::new(),
            "key".into(),
            Some("http://127.0.0.1:1"),
            OpenAiConfig::default(),
            None,
        );
        let request = ChatRequest {
            system: String::new(),
            input: Input::Full(vec![Turn {
                role: Role::User,
                parts: vec![Part::File(zip.clone())],
            }]),
            tools: Vec::new(),
            cache_key: String::new(),
            job: "mood",
            answer_now: false,
        };
        assert_eq!(
            openai.upload_files(&request, &HashMap::new()).await,
            vec![None]
        );

        // And with code = false, file_content does not claim /mnt/data or upload failure
        // for sandbox-only files.
        let mut bytes = 0;
        assert_eq!(
            file_content(&zip, None, false, &mut bytes),
            vec![
                json!({"type": "input_text", "text": "[data.zip is attached, but you can't open this kind of file here]"})
            ]
        );
        assert_eq!(
            file_content(&pdf, Some("file-1"), false, &mut bytes),
            vec![json!({"type": "input_file", "file_id": "file-1"})]
        );
    }

    #[test]
    fn flex_fallback_prices_at_standard_and_skips_auth_or_credit_retry() {
        let error = |status: u16, message: &str| -> anyhow::Error {
            ApiError {
                provider: "openai",
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                message: message.into(),
            }
            .into()
        };
        let mood = ChatRequest {
            system: "Be brief.".into(),
            input: Input::Full(vec![Turn {
                role: Role::User,
                parts: vec![Part::Text("hi".into())],
            }]),
            tools: Vec::new(),
            cache_key: "test".into(),
            job: "mood",
            answer_now: false,
        };
        let mut body = client().request_body(&mood, &[]);
        assert_eq!(sent_tier(&body).as_deref(), Some("flex"));

        // Auth and out-of-credit errors must not fall back from flex to standard.
        assert!(!fallback_from_flex(
            &mut body,
            &error(401, "invalid api key")
        ));
        assert!(!fallback_from_flex(&mut body, &error(403, "forbidden")));
        assert!(!fallback_from_flex(
            &mut body,
            &error(429, "You exceeded your current quota")
        ));
        assert_eq!(sent_tier(&body).as_deref(), Some("flex"));

        // Transient flex failure drops service_tier so spend is priced at standard (full) rate.
        assert!(fallback_from_flex(&mut body, &error(503, "high demand")));
        assert_eq!(sent_tier(&body), None);
        let response = json!({
            "id": "resp_1",
            "model": "gpt-6.1-sol",
            "usage": {"input_tokens": 1_000_000, "output_tokens": 0},
            "output": [],
        });
        let used = price::chat_cost(&response, sent_tier(&body).as_deref());
        assert!((used.usd - 2.0).abs() < 1e-9, "usd={}", used.usd);
    }

    #[test]
    fn example_config_leaves_service_tier_unset() {
        assert_eq!(OpenAiConfig::default().service_tier, None);
        let config =
            crate::core::config::Config::parse(include_str!("../../../config.example.toml"))
                .unwrap();
        assert_eq!(config.ai.openai.service_tier, None);
    }

    #[test]
    fn audio_parts_are_skipped_safely() {
        let turns = vec![Turn {
            role: Role::User,
            parts: vec![
                Part::Text("[Voice message]".into()),
                Part::Audio(ModelFile {
                    name: "voice-message.ogg".into(),
                    mime: "audio/ogg".into(),
                    data: Arc::new(b"OggS".to_vec()),
                }),
            ],
        }];
        let items = input_items(&turns, &[], true);
        assert_eq!(
            items,
            vec![json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "[Voice message]"}]
            })]
        );
    }

    #[test]
    fn upload_cache_respects_ttl_and_removes_stale_ids() {
        let mut cache = UploadCache::default();
        let now = Utc::now();
        let k1 = [1u8; 32];
        let k2 = [2u8; 32];
        cache.insert(k1, "file_1".into(), now + UPLOAD_CACHE_TTL);
        cache.insert(k2, "file_2".into(), now + UPLOAD_CACHE_TTL);

        assert_eq!(cache.get(&k1, now).as_deref(), Some("file_1"));
        assert_eq!(
            cache.get(&k1, now + TimeDelta::days(28)).as_deref(),
            Some("file_1")
        );
        // Past 29 days, the entry expires and is no longer reused.
        assert_eq!(cache.get(&k1, now + TimeDelta::days(29)), None);

        // Removing a rejected file_id evicts only matching entries.
        cache.remove_ids(&["file_1".into()]);
        assert_eq!(cache.get(&k1, now), None);
        assert_eq!(cache.get(&k2, now).as_deref(), Some("file_2"));

        let err400 = anyhow::Error::new(ApiError {
            provider: "openai",
            status: reqwest::StatusCode::BAD_REQUEST,
            message: "No such file: file_1".into(),
        });
        assert!(is_invalid_file_error(&err400));
        let err500 = anyhow::Error::new(ApiError {
            provider: "openai",
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            message: "file not found".into(),
        });
        assert!(!is_invalid_file_error(&err500));
    }
}
