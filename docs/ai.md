# The `ai` module

`src/ai/` is how the bot talks to AI models. Every provider (Claude, OpenAI and Gemini) implements one trait, `ChatProvider`. The rest of the bot only sees the types in `src/ai/mod.rs`: a conversation is a list of `Turn`s, and an answer arrives as a stream of `ChatEvent`s.

What stays outside the providers, so every provider reuses it: Discord, message splitting, media extraction, the tool loop, and the bot's own tools. The Discord side of chat is in [chat](features/chat.md); the core (config, database, `BotCtx`, utilities) is in [architecture](architecture.md).

All three providers are called over plain HTTP with `reqwest` and `serde_json`, with a small parser for the streamed answers in `sse.rs`. There is no client crate: the official SDKs aren't in Rust, and community crates tend to lag behind new API features.

## Files

| File | What it holds |
|---|---|
| `mod.rs` | The shared types (`Turn`, `Part`, `Input`, `ChatRequest`, `ChatEvent`, `Done`, `ToolConcurrency`, `CachedMediaRef`), the `ChatProvider` trait, `AiConfig` and `Provider` (the `[ai]` config), `Ai` (the providers the bot has), and `next_input` |
| `complete.rs` | `complete`: running a request to the end without showing it anywhere, for background jobs, with parallel `ReadOnly` tool batching (`MAX_CONCURRENT_READONLY_TOOLS = 6`) |
| `sse.rs` | `SseParser`: splits a streamed body into server-sent events (linear-time scanning with a `scanned` cursor, 32 MiB buffer cap) |
| `api.rs` | `send_retrying` (trying again when an API is busy, honouring `Retry-After`) and `error_message` (the message of an error answer), shared by Claude, OpenAI and the Image API |
| `fallback.rs` | `ApiError`, telling outages from bad requests, `send` (one retry without a connection), `State` and `Watched` (moving chat to the backup provider) |
| `spend.rs` | `Spend`: what one provider costs this month, budget warnings, reading the real bill through the `Bill` trait |
| `openai/mod.rs` | The OpenAI provider (Responses API) and `OpenAiConfig` |
| `openai/price.rs` | List prices per model, and what one response or picture cost |
| `openai/billing.rs` | Reading OpenAI's Costs API with an Admin key |
| `openai/images.rs` | `Images`: drawing pictures with the Image API (GPT Image 2.6) |
| `claude/mod.rs` | The Claude provider (Messages API), `ClaudeConfig`, `ContentKey`, pause and retry handling |
| `claude/messages.rs` | Turns as Claude's messages, the tool list and the system block |
| `claude/collect.rs` | `Collector`: rebuilds Claude's streamed content blocks and turns them into `ChatEvent`s |
| `claude/batch.rs` | Half-price jobs through the Message Batches API: a batch of one, polled, replayed into `Collector` as if streamed |
| `claude/keep_warm.rs` | `KeepWarm`: bounded multi-slot (`MAX_SLOTS = 3`) pinging of chat's hour-long prompt caches before expiry, protecting guild caches from single-turn DM eviction, and counting savings (`claude_keep_warm`) |
| `claude/uploads.rs` | Files API IDs kept in `claude_uploads` and canonical URL mappings in `claude_url_cache` (bounded in-memory caches + hourly expiry pruning) |
| `claude/price.rs` | List prices per model, and what one response cost |
| `claude/billing.rs` | Reading Anthropic's Cost API with an Admin key |
| `gemini/mod.rs` | The Gemini provider (Interactions API), `GeminiConfig`, and `Collector`, which rebuilds the streamed steps |
| `gemini/files.rs` | `Files`: uploading videos and documents (PDFs, Office files) with Gemini's Files API |
| `gemini/music.rs` | `Music`: generating and iteratively editing music with Google's Lyria 4 via `/v1beta/interactions` |
| `gemini/price.rs` | List prices, and what one interaction cost |
| `gemini/starter.rs` | `Starters`: the stored interaction each new conversation continues from, so Gemini's cache can reuse the system prompt and tools |

## The types

A `Turn` is one message in the conversation: a `Role` (`User` or `Assistant`) and a list of `Part`s.

```rust
pub enum Part {
    Text(String),
    System(String),             // trusted per-turn context/instructions (`system_input` on Gemini)
    Image(ModelImage),          // from util::media: a MIME type and Arc<Vec<u8>> bytes
    File(ModelFile),            // any other attachment: name, MIME type, Arc<Vec<u8>> bytes
    CachedUpload { key: [u8; 32], url: String, mime: String, name: String }, // provider-cached ref skipping CDN download
    Video(ModelFile),           // a video as it is, only for a provider that watches videos (Gemini)
    YouTube(String),            // a YouTube link, the same
    Audio(ModelFile),           // audio as it is (like a voice message), only for a provider that hears audio (Gemini)
    ToolResult { call_id: String, output: String, images: Vec<ModelImage>, files: Vec<ToolFile> },
    Native { provider: String, model: String, rounds: Vec<NativeRound> },
}
```

`ModelImage.data` and `ModelFile.data` use `Arc<Vec<u8>>` so turns and retry inputs share media bytes without deep copies. `Native` is an answer as the provider wrote it, round by round. A `NativeRound` is the provider's own JSON for one round of the tool loop (`output`) plus what the bot's tools answered (`results`). See "History and native replay" below.

A request says what the model should continue from:

```rust
pub enum Input {
    Full(Vec<Turn>),                                 // the whole conversation, oldest first
    After { continuation: String, new: Vec<Turn> },  // only what's new since an earlier answer
}

pub struct ChatRequest {
    pub system: String,       // never changes between requests, so it can be cached
    pub input: Input,
    pub tools: Vec<ToolDef>,  // the bot's own tools, always in the same order
    pub cache_key: String,    // requests with the same key share a cache ("discord:<channel>")
    pub job: &'static str,    // "chat", "chime", "emoji", "reflection", "mood", "diary", "hunger_games", "catch_up", "explain", "translate", "curt"; picks the job's settings
}
```

A `ToolDef` is a name, a description and a JSON Schema for the arguments. A `ToolCall` is the model asking to run one (an ID, the name, and the arguments parsed as JSON; arguments that aren't valid JSON arrive as a JSON string, so the tool can report the mistake).

The answer streams in as events:

```rust
pub enum ChatEvent {
    TextDelta(String),
    Activity(Activity),  // Thinking, SearchingWeb, RunningCode, Writing (for the status line)
    Progress(String),    // Claude's note between tool calls, the whole note so far
    Done(Done),
}

pub struct Done {
    pub continuation: Option<String>,  // OpenAI's response ID or Gemini's interaction ID; None for Claude
    pub model: Option<String>,         // actual model ID that answered (populated by Claude, OpenAI, and Gemini)
    pub setup: Option<String>,         // prompt/tool fingerprint for Claude thinking compatibility
    pub tool_calls: Vec<ToolCall>,     // empty means the answer is final
    pub files: Vec<GeneratedFile>,     // files the model's code made
    pub native: serde_json::Value,     // the provider's raw output for this round
}
```

## The `ChatProvider` trait

From `src/ai/mod.rs` (doc comments trimmed):

```rust
#[async_trait]
pub trait ChatProvider: Send + Sync {
    fn name(&self) -> &'static str;   // "openai", "claude", "gemini"
    fn model(&self) -> &str;

    fn sends_full_history(&self) -> bool {
        false
    }

    fn watches_video(&self) -> bool {
        false
    }

    fn hears_audio(&self) -> bool {
        false
    }

    fn opens_files(&self) -> bool {
        false
    }

    fn supports_cached_media_refs(&self) -> bool {
        false
    }

    async fn cached_upload_for_url(&self, _canonical_url: &str) -> Option<CachedMediaRef> {
        None
    }

    async fn record_uploaded_url(&self, _url: &str, _key: [u8; 32], _mime: &str, _name: &str) {}

    async fn maintain_uploads(&self, _now: chrono::DateTime<chrono::Utc>) {}

    async fn stream(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>>;

    async fn download_file(&self, file: &GeneratedFile) -> anyhow::Result<Vec<u8>>;
}
```

Some Rust terms here:

- `#[async_trait]` (from the `async-trait` crate) lets a trait have `async fn` methods that can be called through `dyn ChatProvider`.
- `Send + Sync` means a provider can be shared between threads and tasks. The bot keeps providers as `Arc<dyn ChatProvider>`: a shared pointer to "some type that implements the trait".
- `stream` returns the receiving end of a `tokio::sync::mpsc` channel. The provider spawns a task that reads the HTTP stream and sends events into the channel until `Done` or an error. Dropping the receiver stops the request: the provider's task notices that sending failed and returns.
- `sends_full_history`, `watches_video` and `hears_audio` have a default body, so a provider only overrides them when it needs to. Claude returns `true` from `sends_full_history`: every request carries the whole conversation, so history sends every turn's media and never changes earlier turns (see [chat](features/chat.md)). Gemini returns `true` from `watches_video` and `hears_audio`: history then sends posted videos as `Part::Video`, YouTube links as `Part::YouTube`, and Discord voice messages as `Part::Audio`, instead of frame grids or a note saying the model can't listen. Claude and OpenAI skip those parts safely.

## The tool loop

The tool loop lives outside the trait, so every provider gets the same tools. There are two copies of it:

- `answer::stream_answer` in `src/features/chat/answer.rs`, for answers in Discord: it also redraws the reply asynchronously via a coalescing `ScreenUpdater` background task (`reply.show` + `is_already_deleted`), shows what each tool or batch is doing in the status line (`Feature::tool_status`), and stops on ❌. At most 8 rounds of tools (`max_tool_rounds`).
- `ai::complete` in `complete.rs`, for work nobody watches: chime-ins (`chat/chime.rs`), emoji descriptions (`chat/emoji.rs`), memory's reflection, mood and diary jobs, routines (`routines/`), and Hunger Games rounds (`games/hunger_games/writer.rs`). The caller passes a `ToolRunner` (declaring `run` and `concurrency`, returning `ToolReply`: text, and sometimes pictures the model sees with it, like `get_message` in a chime-in) and a round limit. It returns `Completed`: the last round's text, the continuation, and every round's `NativeRound`.

Both work the same way: send the request, read events until `Done`, and if `Done` lists tool calls, partition them via `partition_tool_batches` into contiguous `ToolConcurrency::ReadOnly` runs (executed concurrently up to `MAX_CONCURRENT_READONLY_TOOLS = 6`) separated by sequential `ToolConcurrency::Mutating` barriers, preserving exact `done.tool_calls` result order, then build the next input with `ai::next_input` and send again.

A round limit never ends in an error by itself. After the last round of tools comes one more request with `ChatRequest::answer_now` set, and `ai::last_tools` adds a note to that round's last tool result saying she answers next. Single-shot jobs with `max_rounds == 0` and no bot tools leave `answer_now` off so built-in tools aren't unnecessarily forced to `tool_choice: none`. The tools stay in the request (they're part of the cached prefix); each provider just forbids calling them: Claude `"tool_choice": {"type": "none"}`, OpenAI `"tool_choice": "none"`, Gemini `generation_config.tool_choice: "none"`. Built-in tools that don't come back as tool calls aren't the loop's concern. Only a model that still calls tools in that round fails with "kept calling tools".

`next_input` (in `mod.rs`) is where the providers differ:

- With a `continuation` (OpenAI), the next input is `Input::After` with only the tool results. OpenAI remembers its own output.
- Without one (Claude), it is the whole conversation again, plus an assistant turn holding this round's `Part::Native` output, plus a user turn with the tool results. Claude needs its own tool calls (and the thinking before them) back, exactly as written.

A tool result can also carry files (`ToolOutput::files`, from `ToolReply::opened`: a `ToolFile` with a `FilePart` saying which pages, sheet, cells or stretch of time), for a provider that `opens_files` (Gemini). Gemini uploads them with the Files API like posted files and puts them in the `function_result` as `document`, `video` or `audio` blocks with `processing` for the part (`opened_block`): `page_options` (`start_page`, `end_page`, `content_layers: ["page_text"]`), `spreadsheet_options` (`sheet_index`, `visible_cells`), or `start_offset`/`end_offset`. They aren't saved with the answer (Gemini keeps them, and they can be large), and Claude and OpenAI never get them, since `get_message` only offers `open_files` to a provider that opens files. Checked live on Neon on 2026-11-21: a Word file's page 2 in a `function_result` was read correctly.

A tool result can carry pictures as well as text (`ToolOutput::images`, from a `ToolReply`), like the profile picture from `look_at_profile_picture` or sandbox `inspect_images`. `util::media::prepare_for_model` bounds each image to `<= 1568 px` per side and `<= 3.5 MiB` (taking a zero-reencode fast path when already within bounds), and Claude's `tool_result` builder (`claude/messages.rs`) also skips any image exceeding its `CLAUDE_MAX_BASE64_BYTES` (5 MiB) base64 limit with an explanatory note. Claude gets them as `image` blocks inside the `tool_result`; OpenAI gets a `function_call_output` whose output is a list of `input_text` and `input_image`. The pictures are saved with the answer's rounds (base64 in `native_json`, `saved_images` in `ai/mod.rs`), so a conversation read back later is byte for byte what Claude saw (when chat's `native_json` compaction replaces >4 KiB `"data"` blobs with `"[omitted media bytes]"`, `saved_images::deserialize` safely skips omitted entries). Until #160 they weren't saved, and the next answer in the conversation sent that tool result without its picture: Claude saw an earlier turn change, dropped all thinking after it (`Claude left out earlier thinking … (prefix_binding_mismatch)`, with `pattern=tool_results_rewritten`) and missed the prompt cache from there on. A profile picture is about 350 tokens to Claude, cached after the first time. Answers saved before #160 still have no pictures, and age out with `native_json` after 60 days.

A tool can also hand chat files for the answer itself (`ToolReply::files`, each a `ReplyFile` with a name, the bytes and a note for the history), like a picture `draw_picture` drew. Chat attaches them to the reply's last message when the answer ends, so they don't come as a separate message.

## Jobs

Every request names its job, and each job runs with its own settings (`Job` in `mod.rs`): a model, an effort, whether it gets the web (web search and fetch) and code (code execution, and on Claude the skills), and whether it waits for a half-price answer (`batch`, see [Half price for jobs that can wait](#half-price-for-jobs-that-can-wait)). `job_settings` takes them from `[ai.<provider>.jobs.<job>]` in config.toml, then from `Job::builtin`, then from the provider's own settings:

| Job | Model | Effort | Web | Code | Why |
|---|---|---|---|---|---|
| `chat` | main | main | yes | yes | Her answers. It can't change model: its history is saved and continued with the main one. |
| `chime` | Claude Haiku (`low` effort, `5m` cache TTL), Gemini Helium, OpenAI main (`"vivy:chime"` cache key) | low (Claude) / main | no | no | Chime-in reactions. They use their own lean system prompt (`chime_prompt.md`, plus the server's `<vivy_self>` and compact emoji list so read-only and react rolls share one cached starter), only `UNPROMPTED_TOOLS`, and no web search or code execution (`web: false`, `code: false`). Nobody replies to a reaction, so Claude defaults `chime` to Haiku at low effort with a 5-minute TTL (saving 2× 1h cache-write costs), while OpenAI isolates its cache under `"vivy:chime"`. |
| `emoji` | Claude Haiku, Gemini Helium (OpenAI: main) | low | no | no | Describing a picture in one line. |
| `catch_up`, `explain`, `translate` | Claude Haiku, Gemini Helium (OpenAI: main) | low | no | no | The Apps menu helpers (`chat/apps.rs`): summing up, explaining or translating messages, privately. Plain reading, so the cheap model. |
| `curt` | Claude Haiku, Gemini Helium (OpenAI: main) | low | no | no | Her short, annoyed answer to someone on her blocklist who lost chat (`chat/blocklist.rs`). No tools or history, so it stays cheap. |
| `mood` | main | low | no | no | A short rewrite of her mood file. Batched. |
| `reflection`, `diary` | main | main | yes | no | Her judgement and her voice, so her own model; the web to look things up. Batched. |
| `hunger_games` | main | low | no | no | A Hunger Games round as JSON: her voice, but fast, so the next round is ready while people read. Written by OpenAI by default, whichever provider chats (`provider` in `[features.games.hunger_games]`), so the settings that count are `[ai.openai.jobs.hunger_games]`. |

Only `mood`, `reflection` and `diary` have `batch` built in. Everything else has someone waiting: chat, chime-ins (a reaction an hour late makes no sense), emoji (chat waits for the description), the Apps menu helpers and Hunger Games rounds.

### Half price for jobs that can wait

A job with `batch = true` costs half, and its answer takes minutes instead of seconds. Each provider does it its own way:

- **Claude** (`claude/batch.rs`): the request goes to the Message Batches API as a batch of one, with the same body minus `"stream"` and `"fallbacks"` (batches refuse `fallbacks` with a 400, so a batched job stays on its own model; the betas are the same). Setting `batch_wait_minutes = 0` disables batching and sends directly to `/v1/messages`. Vivy asks every 30 seconds whether it ended, checks that `results_url` points at Anthropic's API before sending `x-api-key`, downloads the one result line (retrying busy statuses with `api::send_retrying`), and `batch::events` turns the whole message into the events a stream sends (`message_start`, each block whole in `content_block_start` and `content_block_stop`, `message_delta`), so `Collector` reads it like any answer and the tool loop doesn't know the difference. A failed check just waits for the next one. After `batch_wait_minutes` (60) the batch is canceled, and transient failures fall back to `/v1/messages` (non-retryable `OutOfCredit`, `401`, and `403` errors are propagated immediately instead of re-spending on standard). A batch answer that pauses (`pause_turn`) continues the normal way. Its token cost goes to the spend at half while the $0.01 web-search fee stays full price. `live_batch` (ignored) runs a two-round tool loop through batches on Haiku with `VIVY_ANTHROPIC_API_KEY`; not run yet, since the sandbox's key was refused (401) on 2026-11-22.
- **Gemini** and **OpenAI**: `"service_tier": "flex"` on the normal request. Same half price, but no polling: the request just takes longer. Gemini's stream sends keep-alives every 15 seconds while it waits, so the read timeout doesn't cut it off; measured on Hydrogen on 2026-11-22, "Say hi" took 2 to 3.5 minutes on flex against 2.5 seconds on standard (`live_flex`, ignored, sends a mood check on Helium) (Google aims for 1 to 15 minutes). Flex is never moved to the standard tier by itself, so when the request fails (flex full, which Gemini answered right away in a test with 503 "currently experiencing high demand", or a model flex doesn't take) it's sent once more without `service_tier`, after the usual two retries; auth errors (`401`/`403`) and out-of-credit errors aren't retried on standard. The retries and the move to the standard tier are logged at info level, so they stay on stdout; only a job that still fails warns in the log channel ("reflection failed, trying again later", "mood check failed"). A flex answer that breaks partway fails like any other; the reflection and diary try again 3 hours later, the mood at its next check. The response (or the actual tier sent after any fallback) says which tier answered (`service_tier`), and the price halves the tokens (not Google's searches or OpenAI's web searches).

Each round of a tool loop is its own request, so a reflection with 10 rounds of memory commands waits 10 times. On Claude a small batch usually ends in a few minutes, so a reflection can take an hour or more; nothing waits on it, and the hourly loop starts the next one after it. Note for OpenAI: the free daily tokens of the data-sharing program may already cover these jobs, and then flex only makes them slower; turn it off with `batch = false` in `[ai.openai.jobs.<job>]`.

On Claude, a request whose job has no bot tools (emoji, mood, hunger_games) is one round, so only its system prompt is cached, not the conversation. Chat answers (`job == "chat"`) cache the system prompt and tools for an hour when `cache_prompt_for_an_hour` is on; chime-ins and everything else cache for 5 minutes.

### Keeping the chat cache warm

`claude/keep_warm.rs`. The hour counts from the start of the last request that read or wrote the cached prompt and tools, and a read starts it over for free. So `keep_cache_warm_minutes` (58) after the last use, a ping sends that slot's model, system prompt, tools, thinking, effort and skills (without any channel `container.id`) with one `"."` message, `max_tokens: 0` and no streaming: Claude reads the cache and stops, billing only the read (about $0.003 for 14k tokens, against $0.11 to write them again). `KeepWarm` tracks up to `MAX_SLOTS = 3` distinct `(model, system, tools)` prefix slots simultaneously so an active guild's warm cache isn't wiped by another server or a single-turn DM (single-turn DMs never evict an established warm guild cache when `MAX_SLOTS` is full, and expired/stale slots are evicted first). Every chat request (and chime-in hitting an existing warm slot) with a matching `prefix_key` counts as a use once the request succeeds, so while people talk no ping goes out. Pings stop `keep_cache_warm_hours` (36) after each slot's last chat, since 40 pings cost as much as one write, and failed pings also stop retrying once the cache is already cold (an hour past the last use), past that stop time, or on non-retryable auth/credit errors (`OutOfCredit`, `401`, `403`); they start again with the next chat (after a restart too: a ping copies the last chat request). Pings are spent as the job `keep_warm`. Each day in `claude_keep_warm` counts pings and their cost, cold pings (a ping that had to write the cache, so the wait is too close to the hour; also logged as a warning), and saves (a chat request over an hour after the last chat that found the cache warm thanks to a ping, with the write it saved, `price::hour_write_saved`). The status picture shows the month's savings minus the pings' cost next to the cache hit rate, once a ping has run.

## Claude

`claude/mod.rs`. One `POST /v1/messages` with `"stream": true` per round. Claude keeps nothing between requests, so each one carries the whole conversation.

**The request body** (`Claude::request_body`):

The job's settings (see [Jobs](#jobs)) pick the model, the effort and the built-in tools; `Claude::run_for` works them out into a `Run`.

- `system`: one text block with `cache_control`, marking the end of the part every request shares. For chat and chime-ins it says `"ttl": "1h"`.
- `tools`: Claude's built-in `web_search` and `web_fetch` when the job has the web (with `response_inclusion: "excluded"`, so search results and pages her code already filtered aren't sent back, stored in the history, or re-sent later; web search also gets `max_uses` from `web_search_max_uses`, 5 by default, so one request makes at most 5 searches at $0.01 each, and past that a search returns a `max_uses_exceeded` error and she answers with what she found), `code_execution` when it has code (and `code_execution` is on), then the bot's tools with `eager_input_streaming` (`messages::tools`). The bot's `memory` tool is sent as a normal tool, not as Claude's own memory tool, because that one comes with Anthropic's instruction to log task progress in memory.
- `thinking`: adaptive (it can't be turned off; `effort` in `output_config` sets how much), with `block_binding.prefix_mismatch_behavior = "drop_block"`: if an earlier turn ever changes, Claude drops the thinking after it instead of failing the request. The response lists what it left out, and `collect.rs` logs it. When Claude says what changed (the unpublished `anthropic-thinking-prefix-mismatch` header), `claude/mod.rs` logs that too.
- `cache_control` at the top level, so the conversation up to its newest message is cached for the next request (left out when the job has no bot tools, since it's one round).
- `fallbacks: "default"` when `fallbacks` is on (not for Haiku, which has no model to fall back to): if the model declines, the API retries on another Claude model. This is Anthropic's server-side model fallback, not the provider fallback below.
- `container`: only when the job has code execution — Anthropic's skills (`xlsx`, `docx`, `pptx`, `pdf` by default) and the ID of the code execution container this `cache_key` used last, so files stay around between answers in a channel (cached in memory per `cache_key` and FIFO-capped at `MAX_CONTAINERS = 128`).

When the request has bot tools (chat, chime-ins, reflection, diary), `thinking.display` is `"updates"`: Claude's short progress notes between tool calls come back as text in their `thinking` blocks, and `collect.rs` sends them on as `ChatEvent::Progress` for chat's status line. The rest of the thinking stays empty, as with the default `"omitted"`. Jobs without tools (mood, emoji) leave `display` out.

Beta headers: `thinking-binding-controls-2026-08-01`, `thinking-display-updates-2026-08-18`, and `server-side-fallback-2026-07-01` when `fallbacks` is on.

**Building the messages** (`messages::to_messages`): text, pictures and tool results become content blocks. An assistant turn with a `Part::Native` written by `"claude"` with the same model is replaced by its rounds, exactly as stored. Any other assistant turn sends only its text. A file becomes a note naming it and a `document` block for PDFs (so Claude reads them). An uploaded picture gets a note too when code execution is on, saying its name in the container (`image_name`: `image-1a2b3c4d.png`, from `ModelImage::file_name`, a 32-bit FNV-1a hash of the bytes, so pasted screenshots that Discord all calls `image.png` don't overwrite each other; `.jpeg` when it's made smaller first). Uploaded files and pictures are copied into the code execution container with `container_upload` blocks (`container_uploads`). Claude only copies the ones the newest message lists, and at most 16 in one message (more is a 400), so every person's message (not tool results) ends with blocks for the newest 16 files and pictures up to and including it, its own and earlier ones', like the picture on the message it replies to; when there are more, a note says older ones may be missing. Listing them on every message, not only the newest, means a message never changes when a newer one comes after it, so the prompt cache and earlier thinking stay valid. Checked against the API on 2026-10-20: an upload listed only on an earlier message doesn't reach a new container. If a chain starts with one of the bot's messages, a short user message is put first, since Claude requires the user to speak first.

**Uploads**: pictures and files go through the Files API: uploaded once, then sent by `file_id` (see "Uploads" below). Up to 4 are uploaded at once. Pictures over 2000 pixels a side or 5 MB are made smaller first (`util::media::shrink_image`), because Claude rejects big ones once a request has more than 20 pictures. `Part::CachedUpload` resolves previously uploaded canonical Discord URLs directly to their `file_id` without re-downloading bytes, falling back to downloading `url` and re-uploading if Anthropic ever purges a file early. A picture that fails to upload is sent inline as base64 (encoded off-thread via `spawn_blocking` above 64 KiB).

**Retries**: 429, 500, 502, 503 and 529 are retried twice, after 2 and 6 seconds, or after the wait the answer's `Retry-After` header asks for when that is longer (up to 60 seconds; see `api::send_retrying`). Each retry is an info line, not a warning: the log channel only hears about the failure that comes after the last try. Expired code execution containers and missing uploads are checked together before retrying, so when both expire at once the stale container ID is dropped before uploads are re-sent.

**Reading the stream** (`collect.rs`): the answer arrives as content blocks (thinking, text, tool calls, built-in tools' results), each opened by `content_block_start`, filled by deltas and closed by `content_block_stop`. `Collector` rebuilds the blocks exactly as Claude wrote them, signatures included, because they go back into the conversation unchanged, and strips any sparse `Value::Null` holes on finish. On the way it sends `TextDelta`s, `Activity` events (mapping only explicit code-execution server tools to `RunningCode`, so deferred tool-search calls like `tool_search_tool_bm25` don't misreport code execution or demote text), and a `Progress` event whenever a thinking block's text grows (only progress notes have text). Tool arguments stream as text and are parsed at the end of the block. A block that comes with its whole input in `content_block_start` and no deltas keeps that input: an input changed on the way back makes Claude leave out all thinking after it. An `error` event mid-stream becomes an `ApiError` (529 for `overloaded_error`, 500 for `api_error`), so the fallback reads it the same way as an HTTP error.

- **When a response ends** (`read_answer`):

- `pause_turn` (a long run of built-in tools): the blocks so far are sent back as an assistant message to continue, at most 5 times.
- `refusal`: the answer fails with the category Claude gave.
- `max_tokens`: unfinished tool calls are removed, since the conversation can't hold a call without its result.
- After a server-side fallback (a `fallback` block), only text and finished built-in tool calls before the switch go back into the conversation.
- Files the code saved come from the code execution result blocks; their names are looked up concurrently via `join_all` (`GET /v1/files/{id}`), and `download_file` fetches `/v1/files/{id}/content`.

What each response cost is added to `Spend` (see below), even when it was stopped or failed partway.

## OpenAI

`openai/mod.rs`. One `POST /v1/responses` with `"stream": true` per round. `OPENAI_BASE` in `.env` sets another base URL for an OpenAI-compatible endpoint; `/v1` is added when it's missing.

- The body has `instructions` (the system prompt), `input`, the built-in `web_search` and `code_interpreter` tools (as the job allows, see [Jobs](#jobs)), then the bot's tools as `function` tools, plus the job's model and `reasoning.effort`, `text.verbosity`, `service_tier` (chat answers only, unset by default so they use the account's default unless configured; other jobs use the default, or `"flex"` with `batch`), `"store": true`, `"truncation": "auto"` and `prompt_cache_key`. OpenAI caches automatically. Chat answers across all channels share `vivy:chat`, chime-ins share `vivy:chime` (separate prompt/tool surface so they don't contend on `vivy:chat`), and other jobs use their `cache_key`.
- OpenAI stores every response, so `Done.continuation` is the response ID. The next request sends `previous_response_id` and only what's new. That already carries the earlier reasoning, so OpenAI ignores `Part::Native`.
- Pictures are downscaled if oversized via shared `util::media::shrink_image` and sent inline as base64 data URLs (`spawn_blocking` above 64 KiB).
- Attached files are uploaded concurrently (`PARALLEL_UPLOADS = 4`, preserving positional order) first (`POST /v1/files`, kept 30 days so stored responses that point at them still work). PDFs and Office files are also given to the model to read as `input_file` (at most 50 MB per request). Types the code interpreter takes go into its container (and sandbox-only files aren't uploaded when the job has code execution off). Other files get a note saying they're attached but can't be opened.
- When the job has the code interpreter, pictures (PNG, JPEG and GIF, the types it takes) are uploaded too, named like on Claude (`ModelImage::file_name`), and go into its container, with a note after the picture saying where (`/mnt/data/image-1a2b3c4d.png`).
- Files the code interpreter made come from `container_file_citation` annotations; `download_file` reads them from `/v1/containers/{container}/files/{file}/content`.
- 429, 500, 502 and 503 are retried twice, after 2 and 6 seconds (or a longer `Retry-After`/`retry-after-ms`, up to 60 seconds). Stream errors become an `ApiError` (500 for `server_error`, 429 for rate limits and `insufficient_quota`, 400 otherwise).
- When the stream ends with `response.completed` (or `response.incomplete`, which skips any truncated `function_call`s), `parse_done` sets `Done.model` from `response["model"]` (falling back to the request's `effective_model`), and `add_spend` prices the response's `usage` with `price::chat_cost` using the tier that actually answered and adds it to OpenAI's `Spend` (see below).

## Gemini

`gemini/mod.rs`. One `POST https://generativelanguage.googleapis.com/v1beta/interactions` with `"stream": true` per round, with the key in the `x-goog-api-key` header. This is Google's Interactions API, the newer one that `generateContent` is being moved to. The default model is Gemini 4 Neon (`gemini-4-neon`, 1M tokens of context, 64k out); Gemini Helium (`gemini-helium`, 1M unified context, 64k default sync out), Carbon (`gemini-4-carbon`), Hydrogen (`gemini-4-hydrogen`), and Argon (`gemini-4-argon`, deprecated) work too. The IDs come from the API's own model list (`GET /v1beta/models`), and Neon and Argon both passed the live test on 2026-11-21 (below).

- The body has `system_instruction` (the system prompt), `input`, the job's `model`, `tools`, `generation_config` (`thinking_level` from the job's effort or `thinking_level`, and `thinking_summaries`) and `"store": true`. Gemini 4 and Helium ignore `temperature`, so it's left out. Trusted per-turn context and instructions (`Part::System`, such as `<context>`, voice-reply notes, and chime-in instructions) are sent as a single `{"type": "system_input"}` step directly before `user_input` (Interactions API `v1beta`) on models that support it (`gemini-helium`, `gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`), giving them system-level authority without breaking the prompt cache; when consecutive user turns appear without an intervening `model_output` (such as replying to someone else's message), their `Part::System` blocks are hoisted and merged into a single `system_input` directly before the first `user_input` of the run. If a run has no user content, the request carries `function_result` steps, or the model doesn't support `system_input`, they fall back to plain text inside the turn so the API never rejects the request.
- Caching: Gemini only caches on its own (the Interactions API has no cache key, and Gemini 4 has no explicit caches), and since December 4, 2026 Gemini 4 persists evicted implicit caches to SSD for up to 12 hours at no storage fee. On Gemini 4 it caches a stored previous request: a follow-up with `previous_interaction_id` reads everything but its last 2,050 tokens from the cache (Google's note: "Gemini caches the full previous request only if the new request adds at least 2,050 tokens"). So the first request of a reusable multi-turn conversation with bot tools (`chat`, `chime`, or `routines` via `should_use_starter` — skipping one-shot jobs like `reflection` and `diary`) continues a starter (`starter.rs`): an interaction made once per model, system prompt and tool list, holding only those and a short fixed message (`STARTER_MESSAGE`, answered "ok"). It's made on the first request that needs it (deduplicated across concurrent tasks sharing the same key via `Starters::get_or_init`, billed to the `starter` job) and kept in an in-memory LRU cache (`MAX_STARTERS = 64`) keyed by a hash of the three. A starter Gemini no longer has (404) is forgotten and retried in a loop before any flex-to-standard fallback so an expired starter on a busy flex tier still degrades cleanly to standard. Malformed SSE JSON payloads surface as errors instead of being silently dropped (only the `[DONE]` sentinel is skipped). Inside one answer, the tool rounds continue each other and hit the cache too.
- Deferred tools (`defer_tools`, on by default): a request with 8 or more of the bot's tools (chat, chime-ins) adds Gemini's `{"type": "tool_search"}` and marks every function but `memory` (`ALWAYS_LOADED`) `"defer_loading": true`. The model then sees only each deferred tool's name and first sentence, and when it needs one, Gemini looks it up and loads its schema in the same round (`tool_search_call` and `tool_search_result` steps, which pass through untouched). The search's extra model call is billed as `total_tool_use_tokens`, which the cost already counts as input. Measured on Neon on 2026-11-21: "hi" went from 6,694 to 2,822 input tokens, a reminder from $0.043 to $0.029, a question about pins from $0.053 to $0.030, and 12 of 12 questions picked the right tool. The tool list is the same on every request, so the starter still works: 1,795 of 3,844 tokens cached on each question after it. Each tool's first sentence is what the model sees before loading it, so it should say what the tool is for.
- The HTTP client for Gemini waits up to 15 minutes for the next bytes (5 elsewhere): Google says hard prompts can think for several minutes, and asks for at least 15.
- Thinking levels: every Gemini 4 model takes `low`, `medium` and `high`; Neon and Hydrogen also take `xhigh`, and Gemini Helium takes all five (`minimal`, `low`, `medium`, `high`, `xhigh`). `thinking_level()` clamps `xhigh` to `high` on models that don't support it (Argon/Carbon) and clamps `minimal` to `low` on Gemini 4 models (and `gemini-3.8-flash`), so a per-job or global setting can't break a request; `config_warnings` flags any other word at startup. Video processing accepts `auto`, `static`, or `agentic`.
- Built-in tools: `google_search` and `url_context` when the job has the web (search, then read the pages it found or the links people post), `code_execution` when it has code. Then the bot's tools as `function` tools.
- Code execution and videos, audio or PDFs don't mix: Gemini answers 400 "The mime type: application/pdf is not supported for code execution" (`video/mp4`, `video/unknown` for YouTube, `audio/ogg`) whenever the interaction holds one, also on a follow-up whose new turns don't, because Gemini still holds the earlier media. Office files are refused the same way. So a request whose new turns have a video, YouTube link, audio or document goes without `code_execution` (`has_video_or_document`), and when Gemini still refuses for an older one (`refuses_code`), the request is sent once more without it. Whenever `code` becomes `false`, Gemini remembers both the incoming `continuation` and the resulting `done.continuation` in a bounded `NoCodeInteractions` LRU cache (`no_code_interactions`, max 512 IDs) so subsequent follow-ups stay on `code = false` without extra 400 retries. Before 2026-11-21 every Gemini chat with a video, YouTube link or PDF failed this way.
- Gemini stores every interaction (55 days on a paid key), so like OpenAI `Done.continuation` is the interaction's ID, and the next request sends `previous_interaction_id` with only what's new. Gemini keeps its own thinking (and its thought signatures) on its side, so `Part::Native` is ignored.
- `input` is a list of steps: a person's turn is `user_input`, an earlier answer is `model_output` with its text (when the conversation started on another provider), and each tool result is a `function_result` with the call's `call_id` and `name`. The tool loop only keeps the call ID, so the provider remembers each call's name in `call_names` (bounded to the newest 1000 entries in FIFO order, so old answers drop off without clearing concurrent in-flight tool calls).
- Pictures are downscaled if oversized via shared `util::media::shrink_image` and sent inline as `{"type": "image", "data": <base64>, "mime_type": ...}` (using `spawn_blocking` for base64 encoding/decoding above 64 KiB).
- Audio (`Part::Audio`, like Discord voice messages) goes inline as `{"type": "audio", "data": <base64>, "mime_type": ...}` when up to 10 MB (`MAX_INLINE_AUDIO_BYTES`); larger clips are uploaded with the Files API and sent as `{"type": "audio", "uri": ..., "mime_type": ...}`.
- Videos people post and documents are uploaded concurrently (`PARALLEL_UPLOADS = 4`) with the Files API (`files.rs`: a resumable upload, then checked every 2 seconds until Google has processed it) and sent as `{"type": "video", "uri": ..., "processing": video_processing}` or `{"type": "document", ...}`. The model watches the whole video with its sound, not a few frames. Google deletes uploads after 48 hours; uploads from the last 47 are reused by content (the same `ContentKey` hash as Claude's uploads), in memory only, with expired entries evicted on lookup and insert.
- YouTube links in people's messages (`youtube.com/watch`, `youtu.be`, shorts, live) are sent as videos by their link, `{"type": "video", "uri": "https://www.youtube.com/watch?v=...", "processing": youtube_processing}`: only public videos work, at most 10 per request, from the newest 4 messages that link any (`history::youtube_videos`). YouTube's preview thumbnail is still sent as a picture too.
- A YouTube link that starts partway (`t=90`, `t=1m30s`, `start=` on embeds, `#t=`) keeps its start in the link `media::youtube_link` makes (`&t=<seconds>`). Gemini then watches 2 minutes from there in full (`YOUTUBE_CLIP`; `"processing": {"type": "static", "start_offset": "90s", "end_offset": "210s"}`, about 100 tokens a second), with a note saying where it starts. Agentic processing takes no offsets. Checked live on 2026-11-21.
- `processing` is `"static"` (frames once a second with the sound, all at once: best for short clips, the default for posted videos) or `"agentic"` (the model looks through the video and loads the parts it needs: up to 88% fewer tokens on long videos, but slower; the default for YouTube, since a long video watched statically could fill the context window).
- Documents are uploaded the same way and sent as `document`s: PDFs, and Word, PowerPoint and Excel files, Microsoft Office or OpenDocument (`DOCUMENTS`; `document_mime` goes by the type, or the extension when Discord sends plain bytes). Gemini 4 sees a document's pages as pictures (~560 tokens a page) and a spreadsheet's values, formulas and sheet names (checked live on 2026-11-21 with .docx, .xlsx, .pptx and .odt). Gemini can also slice documents (`processing.page_options`, `spreadsheet_options`), videos and audio (`start_offset`/`end_offset` as `"90s"`); Vivy sends whole files for now. A text file (any file that is valid UTF-8: CSV, code, notes, JSON...) goes in as text in a `<file name="...">` block, up to 100 KB (`file_text`), so she reads it and her code can work on it. Gemini's code execution refuses documents that aren't plain text (`application/json` included) and the Files API refuses zips, so inline text is the one way in for all of them. Anything else gets a note saying it can't be opened.
- The stream sends `interaction.created`, then each step as `step.start`, `step.delta`s and `step.stop`, then `interaction.completed` with the `usage` (or `incomplete`/`cancelled`, which fail with a plain error rather than triggering an `Outage::Down` provider fallback). `Collector` rebuilds the steps: `text` deltas become `TextDelta`s, `thought_summary` deltas become `Progress` notes for the status line (only for requests with the bot's tools, when `thought_summaries` is on), function call arguments arrive as `arguments_delta` text and are parsed at `step.stop` (with any still-open steps flushed on `interaction.completed`), `Done.model` is set from `interaction["model"]` (falling back to `effective_model`), and Google Search and URL context steps show what they search for or read. Unknown event and step types are skipped, as Google asks.
- 429, 500, 502, 503 and 504 are retried twice, after 2 and 6 seconds. Errors become an `ApiError` with provider `"gemini"`; an `error` event mid-stream gets the status its code has as an HTTP answer (`gateway_timeout` 504, `internal` 500, `resource_exhausted` 429, `not_found` 404, `invalid_request` 400...), so the fallback reads it the same way. Gemini's "You exceeded your current quota" is OpenAI's wording, so out of credit is recognised already.
- Pictures her code draws (matplotlib charts) come inline in a `model_output` step as `{"type": "image", "mime_type", "data"}` deltas, the same one often twice. `take_pictures` turns each into a `GeneratedFile` named `chart-1.png`, ... whose `location` is the picture itself in base64, so `download_file` only decodes it, and chat attaches it to the reply like Claude's files. The saved steps get a note in its place, so `native_json` stays small. Code execution makes no other files.
- Not used, on purpose (checked 2026-11-21): `google_maps` (Gemini refuses it next to code execution: "'google_maps' and 'code execution' cannot be combined"; Google Search finds places well enough), `file_search` (needs a corpus uploaded ahead), `mcp_server` (remote MCP servers; the bot's tools are local), `computer_use`, and Google Image Search (only for the image models).
- If a `previous_interaction_id` (or OpenAI continuation ID) is no longer found by the provider (HTTP 404, checked via `fallback::is_not_found`), chat catches it on round 0 and transparently retries with `history::build_full_input` (`Input::Full`).
- `live_tool_round` and `live_chart` (ignored) talk to the real API. `live_chart` sends a CSV and expects a chart back as a file. `live_tool_round` runs a real tool round: a PDF and a tool call, then the tool's answer with a picture, continued from the stored interaction (which exercises the code execution retry). `cargo test live_ -- --ignored --nocapture` with `GEMINI_API_KEY` set, and `GEMINI_MODEL` for another model. The sandbox reaches `generativelanguage.googleapis.com` (not `ai.google.dev`).

### Pictures

`openai/images.rs`. `Ai::images` is set whenever `OPENAI_TOKEN` is in `.env`, whichever provider chats, so any feature can draw (the [drawing](features/drawing.md) feature's chat tool does). `Images::draw` takes a `PictureRequest` (model, prompt, pictures to start from, size, quality, format, moderation):

- No pictures: `POST https://api.openai.com/v1/images/generations` (JSON).
- With pictures: `POST /v1/images/edits`, also JSON, with up to 16 pictures as `{"image_url": "data:..."}` in `images`.
- The answer holds the picture in `data[0].b64_json` and the tokens in `usage`, which `price::image_cost` prices; the cost goes to OpenAI's `Spend` as the request's `job`: `"drawing"`, or `"game_art"` for pictures the games ask for, so they get their own line.
- 429, 500, 502 and 503 are retried twice, after 5 and 15 seconds (or a longer `Retry-After`, up to 60 seconds), and no connection is retried once, like chat (`fallback::send`). A 400 (the safety system refused, or a bad size) becomes a `user_error`, so the model reads why and the log channel isn't bothered.

GPT Image 2.6 (2026-11-04, about 50% faster than 2.5) comes as `gpt-image-2.6-flare` (fast, everyday pictures) and `gpt-image-2.6-sunburst` (the most capable, best at precise edits, and keeps details steadier from one edit to the next). It takes the same requests as 2.5: both models drew and Sunburst edited with the bot's exact body on 2026-11-05. Pictures out are still reported at $30 per million; the prices in `price.rs` (text in $5, pictures in $8, out $30, checked for 2.5 on 2026-10-11) weren't rechecked for 2.6 because OpenAI's pricing page can't be reached from the sandbox. Quality goes `low`, `medium`, `high`, `xhigh`, `max`. 2.6's new planning ("complexity") setting and marked-up edits aren't used yet.

## History and native replay

Chat stores conversations itself, in `chat_turns` (see [chat](features/chat.md)), so they don't depend on any provider's memory. `history::build_input` picks:

- `Input::After` when an answer in the chain was written by this provider and model and has a `continuation_id` (OpenAI);
- otherwise `Input::Full` with the whole chain.

So switching providers in the middle of a conversation works: the new provider gets the neutral text of the earlier answers.

For answers, `native_json` keeps the provider's raw output round by round, with the tools' results. When the history goes back to Claude with the same model, the rounds are sent unchanged instead of the turn's text. That keeps the model's earlier thinking (Claude's rule is that thinking blocks only stay valid while everything before them is unchanged), and keeps the request prefix byte-identical so the prompt cache still hits. Any other provider or model gets only the text, because thinking blocks are tied to the model that wrote them. `NativeRound::parse_list` returns `None` for answers saved before rounds existed, which are then sent as text.

Claude's thinking is also tied to the system prompt and tools it was written with, so a new version of the bot that changes either would make Claude drop the thinking of every answer written before, and all thinking after it, on every later request in that conversation. To avoid that, each round saves `setup`, a fingerprint of the system prompt and tools it was sent with (`messages::setup`). `to_messages` takes the thinking out of every answer up to the last one written with a different setup; removing thinking from the start of a conversation is allowed, so newer answers keep theirs. A conversation that spans an update loses its older thinking, and Claude doesn't have to drop anything, so the log line "Claude left out earlier thinking … (prefix_binding_mismatch)" means something else changed an earlier turn. Answers saved before `setup` existed have none and are sent as before.

Thinking is never shown in Discord, apart from Claude's progress notes between tool calls (see [chat's status line](features/chat.md#the-status-line)).

## Uploads

`claude/uploads.rs`. If the same picture got a new `file_id` after a restart, the request would change partway and the prompt cache would miss from there on. So upload IDs are saved in `claude_uploads`, keyed by a `ContentKey`: a 128-bit FNV-1a hash of the bytes plus their length (`claude/mod.rs`). FNV-1a is used instead of Rust's `DefaultHasher` because the saved keys outlive the program, and `DefaultHasher` may change between Rust releases.

- Uploads ask Anthropic to delete them after 30 days.
- An ID is not reused in its last day, so it can't expire halfway through an answer.
- `Uploads` keeps up to `MAX_KNOWN_UPLOADS = 2048` known file IDs and `MAX_KNOWN_URLS = 2048` canonical URL mappings (`claude_url_cache`, stripping Discord's rotating `ex`, `is`, and `hm` query params while preserving resize/transform params) in memory, querying SQLite via `db.read` on cache misses so repeat Discord attachment URLs resolve straight to `Part::CachedUpload` without re-downloading bytes.
- Entries that Claude reports as gone are dropped atomically in a transaction (`Uploads::forget` with `prepare_cached`, cascading deletion across both `claude_uploads` and `claude_url_cache`) and re-downloaded/uploaded on the retry.
- `Uploads::prune_expired` is invoked hourly by `Ai::maintain_uploads` (from `DB maintenance`) to evict expired in-memory `claude_uploads` entries and delete `expires_at < now` rows from `claude_uploads` (while `Uploads::forget` handles cascading `claude_url_cache` cleanup).
- Migration 2 empties `claude_uploads` once: pictures used to all be uploaded as `image.png`, and their upload name is their name in the code execution container, so they're uploaded again under `image-<hash>` names. Migration 3 adds the `claude_uploads_file_id` and `claude_uploads_expires` indexes. Migration 4 adds `claude_url_cache` (`canonical_url`, `content`, `mime`, `name`, `updated_at`) with index `claude_url_cache_content`.

The upload is found by the original's bytes, even when a smaller copy was uploaded, so a big picture is shrunk once.

## Fallback

`fallback.rs`. `provider` under `[ai]` names the main provider and `fallback` the backup, either way round. `Ai::new` wraps the main provider in `Watched`, which passes every event on and reports how each answer ends to a shared `State`.

Every provider returns an `ApiError` (provider, status, message) for error answers, and `ApiError::outage` tells an outage from a bad request:

- **Out of credit**: Claude's "credit balance", a workspace spending limit ("API usage limits"), OpenAI's "quota" or "billing" wording. A 429 counts only with OpenAI's out-of-quota wording, since rate-limit messages can link to the billing page too. Chat moves to the backup for a day.
- **Down**: 500, 502, 503, 504 or 529 after the provider's retries, an overloaded error mid-stream, no connection twice in a row (`fallback::send` waits 2 seconds and tries once more), or a stream that sent nothing for 5 minutes (the HTTP client's read timeout, set in `main.rs`). Chat moves to the backup for an hour.
- Anything else, like a rate limit or a bad request, changes nothing.

A feature that picks its own provider (the Hunger Games' `provider`) takes `ctx.ai.provider(...)` instead: the main one, the backup, or one of the others `main.rs` sets up for every provider whose key is in `.env`. It never moves to the backup, so the Games stay on OpenAI's free tokens even while chat is on its fallback.

Callers take `ctx.ai.chat()` once per answer and keep that provider for the whole answer, since its input is built for it. When the retry time comes, the next answer tries the main provider again; the first one that works moves chat back (`State::worked`), and a failure keeps it on the backup with a new retry time (a concurrent `Down` error won't shorten an active 24-hour `OutOfCredit` backoff to 1 hour). Both switches are logged as warnings, so they reach the log channel. `Ai::switched` tells the control panel's status message about it, with when the main provider is tried again.

## Spend and billing

`spend.rs`, `claude/price.rs`, `claude/billing.rs`, `openai/price.rs`, `openai/billing.rs`, `gemini/price.rs`. There is one `Spend` per provider, each with its own budget, in `Ai::spends`: Claude's and Gemini's when that provider is the main one or the fallback, OpenAI's when OpenAI is one of them or `OPENAI_TOKEN` is set (pictures, and the Hunger Games on its free tokens). The control panel shows each one.

- After each Claude response, `add_spend` (in `claude/mod.rs`) prices its usage (input, cache writes and reads, output, web searches) with `price::cost`, from a table of list prices per model ID prefix. Cache writes cost 1.25 times the input price for 5 minutes and 2 times for an hour (`usage.cache_creation.ephemeral_1h_input_tokens`); web searches $10 per 1000. An unknown model is priced like Opus 5.5.
- After each OpenAI response, `add_spend` (in `openai/mod.rs`) prices it with `price::chat_cost`: uncached input, cached input and output tokens from a table per model ID prefix, twice that on the `fast` service tier, plus $10 per 1000 web searches. Left out, so the estimate runs a little low: long-prompt prices, cache writes, and code interpreter containers ($0.03 a session). An unknown model is priced like gpt-6.1-sol. Pictures are priced by `price::image_cost`.
- After each Gemini interaction, `add_spend` (in `gemini/mod.rs`) prices its `usage` with `price::cost`: `total_input_tokens` plus `total_tool_use_tokens` (pages URL context read) as input, less `total_cached_tokens` at the cache price, and `total_output_tokens` plus `total_thought_tokens` as output, plus $14 per 1000 Google searches. Prices are Google's Standard tier, all checked on its pricing page on 2026-11-21 (from Cherry's screenshots, since the sandbox can't reach it). Gemini 4 Neon costs $3 in, $0.15 cached, $15 out per million. Gemini 4 Carbon costs $2 in, $0.10 cached, $10 out per million until 2026-11-30 and twice that from 2026-12-01 (until 2026-11-21 the code called this table Argon's; Argon's own price wasn't checked, and it's priced like Carbon); the price table switches on that date, so from December Neon is the cheaper of the two. Gemini Helium (and its predecessor Gemini 4 Hydrogen), the cheap model, costs $1.50 in, $0.075 cached, $7.50 out per million. Other models are priced like Carbon. The first 5000 searches a month are free, which the estimate ignores, so it runs a little high. Google has no Admin API for the bill, so there's no `billed_spend` for Gemini.
- `Spend::add` updates `ai_spend` (the month's total) and `ai_spend_jobs` (per job) inside one SQLite transaction (`conn.transaction()`). Months are calendar months in UTC.
- At 80% and 100% of `monthly_budget` under `[ai.claude]`, `[ai.openai]` or `[ai.gemini]` there is one warning each per month (the `warned` column), which reaches the log channel. A budget of 0 turns them off.
- With an Admin key in `.env` and `billed_spend` on, `main.rs` spawns `Spend::follow_bill` with that company's `Bill` on the shutdown tracker, which reads the bill now and every hour (until the bot stops) and replaces the month's total with it:
  - `ANTHROPIC_ADMIN_KEY`: Anthropic's Cost API (`claude/billing.rs`: `GET /v1/organizations/cost_report`, the whole organization, daily buckets, amounts in cents as strings). It asks from the month's first midnight to the next midnight (`ending_at`, UTC), so today's bucket is in. Without `ending_at` Anthropic ends at today's midnight, which on the 1st (UTC) is the start itself, and it answered "Invalid date range" all that day. Invalid or truncated JSON on a 200 answer fails instead of overwriting the month's total with zero.
  - `OPENAI_ADMIN_KEY`: OpenAI's Costs API (`openai/billing.rs`: `GET /v1/organization/costs` with `start_time` at the month's start, the whole organization, daily buckets only, `amount.value` in USD). An ordinary API key can't read it. Daily buckets mean today's spend can show up late, so the estimate fills the gap until the next read. Answers in between add their estimate on top until the next read. A failing read is warned about once, then logged quietly.
- `Spend::this_month` reads through `self.db.read` to give the control panel the month's total, the cost per job (`show_job_costs`) and the cache hit rate (`show_cache_hits`: input tokens read from the cache over all input tokens). `Spend::admin_key` says whether the bill is being read.

Neither Admin API creates API keys, so the cost per job comes from the bot's own counts rather than one key per job. OpenAI has no API for the prepaid credit balance, only for what was spent.

## Tables

| Table | Owner | Columns | What for |
|---|---|---|---|
| `ai_spend` | core (`CORE_MIGRATIONS` 2 in `src/core/db.rs`) | month (`2026-10`), provider, USD, `warned` (highest budget share already warned about, in percent) | The month's total, for the budget warnings and the status message |
| `ai_spend_jobs` | core (`CORE_MIGRATIONS` 3) | month, provider, job, USD, uncached input tokens, cache read tokens, cache write tokens | Cost per job and cache hit rate |
| `claude_uploads` | `claude` (`claude::UPLOAD_MIGRATIONS` v1–v3, run from `main.rs` with every owner's migrations) | content key (hash and length as text), Files API ID, expiry (unix seconds); indexed on `file_id` and `expires_at` | Reusing uploads across restarts |
| `claude_url_cache` | `claude` (`claude::UPLOAD_MIGRATIONS` v4) | `canonical_url` (PK), `content` (indexed via `claude_url_cache_content`), `mime`, `name`, `updated_at` | Skipping Discord CDN downloads for already-uploaded attachments (`Part::CachedUpload`) |
| `claude_keep_warm` | `claude_keep_warm` (`claude::KEEP_WARM_MIGRATIONS`) | day (UTC, `2026-10-11`), pings, ping USD, cold pings, saves, saved USD | What keeping the chat cache warm cost and saved |

Background loops: the timers `"Anthropic bill"` and `"OpenAI bill"` (`"hourly"`), from `Spend::follow_bill`, each only with its admin key; `"Chat cache warmth"` (`"before the cache expires"`), from `KeepWarm::run`, when Claude chats and the pings are on.

## Configuration

`[ai]` in `config.toml` is read into `AiConfig` (`mod.rs`): `provider`, `fallback`, `[ai.claude]` (`ClaudeConfig`), `[ai.openai]` (`OpenAiConfig`) and `[ai.gemini]` (`GeminiConfig`). `config.example.toml` explains each key. Keys come from `.env`: `ANTHROPIC_API_KEY`, `OPENAI_TOKEN` (and optional `OPENAI_BASE`), `GEMINI_API_KEY`, and the optional `ANTHROPIC_ADMIN_KEY` and `OPENAI_ADMIN_KEY`.

`ai_from_env` in `src/main.rs` builds the providers at startup: the main provider and `fallback` (when set and different), plus every other provider whose key is in `.env` so features that pick their own (like the Hunger Games on OpenAI) can use them via `ctx.ai.provider(...)`. Without the main key, `ctx.ai.chat()` returns `None` and chat says it is turned off; a missing fallback key only means there is no fallback. Claude and OpenAI share a `reqwest::Client` with a 10-second connect timeout and a 5-minute read timeout; Gemini uses a 15-minute read timeout for long thinking runs.

## Adding a provider

Gemini was added with these steps, so `src/ai/gemini/` is a worked example.

1. **Write the provider.** Add `src/ai/<name>/mod.rs` with a `GeminiConfig` (`#[derive(Deserialize)]`, `#[serde(default)]`, and a `Default` impl) and a `Gemini` struct that implements `ChatProvider`:
   - `name` returns `"gemini"`; `model` returns the configured model.
   - `stream` turns `request.input` into Gemini's format, posts it through `fallback::send` (so a dropped connection is retried once), and spawns a task that reads the stream with `SseParser` and sends `TextDelta`, `Activity` and finally one `Done` into an `mpsc` channel. Stop reading when sending fails.
   - Put tool calls in `Done.tool_calls` and the raw output in `Done.native`. If Gemini can continue a stored conversation, put its ID in `Done.continuation`; otherwise leave it `None` and override `sends_full_history` to return `true`.
   - Handle `Part::ToolResult` (results go back to the model) and `Part::Native` (replay your own rounds when `provider == "gemini"` and the model matches, or skip it and use the turn's text).
   - Return errors as `fallback::ApiError { provider: "gemini", status, message }`, so the fallback can tell outages from bad requests. If Gemini's out-of-credit wording differs, add it to `ApiError::outage`.
   - `download_file` fetches a `GeneratedFile` by the `location` you gave it.
2. **Register it in `src/ai/mod.rs`:** `pub mod gemini;`, re-export the types with `pub use`, add `Gemini` to the `Provider` enum (`#[serde(rename_all = "lowercase")]` makes it `"gemini"` in the config), add `pub gemini: GeminiConfig` to `AiConfig`, and add `"gemini" => "Gemini"` to `display_name`.
3. **Build it in `ai_from_env` (`src/main.rs`):** add the key's name (like `GEMINI_API_KEY`) to the first `match provider`, and the constructor to the second. Rust checks that every `match` on `Provider` covers the new variant, so the compiler points at any spot you missed.
4. **Document the settings:** add an `[ai.gemini]` section to `config.example.toml`, and the key to `.env.example` and the README.
5. **Spend (optional):** give `Gemini` an `Option<Spend>`, price each response's usage (like `openai/price.rs`) and call `spend.add(job, used)`. In `ai_from_env`, make `Spend::new(db, "gemini", budget)` and push it to `spends`; the control panel then shows it. For the real bill, implement `Bill` for a Gemini billing reader and spawn `follow_bill` in `main.rs` like the other two.

Chat, chime-ins, memory's jobs and the tool loops need no changes: they only use `ChatProvider`.

## Compared to voltgpt

voltgpt used the `openai-go` SDK and kept conversations on OpenAI's side through stored response IDs. Vivy has no SDK and keeps its own history, so Claude (which keeps no state between requests) can be a full provider, and the two can stand in for each other.

Claude is used through the Messages API, not the Agent SDK. There is no official Rust Agent SDK; the community crates start the Claude Code CLI as a subprocess, and the Agent SDK's built-in tools read and write files and run shell commands on the machine, which is the wrong thing to hand to Discord users.
