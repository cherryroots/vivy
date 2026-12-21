//! Producing one answer: stream it from the model into Discord, run the tools it asks for,
//! and attach the files it makes.
//!
//! While the answer streams, the reply is edited once a second. Its last line is a small
//! status (`-# 💭 Thinking…`, `-# 🔧 Reading recent messages…`) that disappears when the
//! answer is done, or turns into `-# ⏹️ Stopped` or `-# ⚠️ Something went wrong: …`.
//! Intermediate text written before tool calls is demoted to small `-# ` subtext above the
//! final answer so multi-step narration stays out of the way.
//! Above the status, while the model works through tools, goes its latest progress note
//! (`-# 💬 Found the reminder, now moving it`), until it starts writing.
//!
//! Files go on the reply's last message when the answer ends: the ones the model made with
//! code, and the ones tools made for the answer ([`ToolReply::files`]), like a picture she
//! drew. So a drawing and the words that go with it are one message.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::util::discord::{Http, MessageId};
use anyhow::anyhow;
use futures::future::{join_all, try_join_all};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::ai::{
    Activity, ChatEvent, ChatProvider, ChatRequest, Done, GeneratedFile, Input,
    MAX_CONCURRENT_READONLY_TOOLS, NativeRound, ReplyFile, ToolCall, ToolConcurrency, ToolDef,
    ToolOutput, ToolReply, last_tools, next_input, partition_tool_batches,
};
use crate::core::errors::is_user_error;
use crate::core::{Asker, BotCtx, Feature};
use crate::util::reply::{LiveReply, page_link_buttons};
use crate::util::shorten;
use crate::util::split::{DISCORD_LIMIT, close_code_block, split_message};

use super::emoji;
use super::store::Written;

/// The fixed instructions. Static, so every request starts the same and hits the cache.
pub(super) const SYSTEM_PROMPT: &str = include_str!("prompt.md");
/// Room kept in the last message for the progress note and the status line.
const STATUS_ROOM: usize = 300;
/// The most characters of the status line, and of the progress note.
const STATUS_LENGTH: usize = 95;
const NOTE_LENGTH: usize = 190;
/// Discord allows 10 files per message.
const MAX_FILES: usize = 10;
/// Shown when the model answered with tools or files only.
const EMPTY_ANSWER: &str = "-# (nothing to say this time; 🔁 asks again)";

pub struct Job {
    pub asker: Asker,
    pub reply: LiveReply,
    pub input: Input,
    pub cancel: CancellationToken,
    /// Kept up to date with the reply's messages, so ❌ on any of them finds this answer.
    pub message_ids: Arc<Mutex<Vec<MessageId>>>,
    /// Full conversation chain and `voice_available` flag so round-0 `Input::After` 404s can
    /// fall back transparently to `Input::Full`.
    pub full_history: Option<(Vec<super::store::Turn>, bool)>,
}

pub enum End {
    Finished,
    Stopped,
    Failed(anyhow::Error),
}

pub struct Outcome {
    pub text: String,
    /// How to continue from this answer. `None` when it didn't finish.
    pub written: Option<Written>,
    pub message_ids: Vec<MessageId>,
    pub end: End,
}

/// The text of the reply so far and the status line under it.
struct Screen {
    reply: LiveReply,
    /// Intermediate text from earlier tool-calling rounds, rendered as muted `-# ` subtext.
    preamble: Vec<String>,
    /// Text of the current (or final) round, rendered at normal size.
    text: String,
    /// The model's latest progress note, shown above the status.
    note: Option<String>,
    /// The notes since the last text. When nothing is written after them, they were
    /// the answer, and go into the text at the end.
    unanswered: Vec<String>,
    status: Option<String>,
    /// What Discord shows now, to skip edits that change nothing.
    shown: Vec<String>,
    message_ids: Arc<Mutex<Vec<MessageId>>>,
    /// The server's custom emoji codes by name, so her `:name:` shows as the emoji.
    emoji: HashMap<String, String>,
    /// Files tools made for the answer, attached when it ends.
    tool_files: Vec<ReplyFile>,
}

impl Screen {
    /// Moves any text written so far in the current round into the muted `-# ` preamble
    /// because a tool call is about to run.
    fn demote_to_preamble(&mut self) {
        let trimmed = self.text.trim();
        if !trimmed.is_empty() {
            self.preamble.push(trimmed.to_string());
        }
        self.text.clear();
    }

    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.preamble.is_empty()
    }

    fn composed_text(&self) -> String {
        compose_text(&self.preamble, &self.text)
    }

    fn render_parts(&self) -> Vec<String> {
        let composed = self.composed_text();
        let text = emoji::with_codes(&composed, &self.emoji);
        render(&text, self.note.as_deref(), self.status.as_deref())
    }

    async fn show(&mut self, ctx: &BotCtx) -> anyhow::Result<()> {
        let parts = self.render_parts();
        if parts == self.shown {
            return Ok(());
        }
        self.reply.show(&ctx.http, &parts).await?;
        self.shown = parts;
        *self.message_ids.lock().unwrap_or_else(|e| e.into_inner()) = self.reply.message_ids();
        Ok(())
    }
}

/// Coalescing background Discord message updater used during streaming and tool runs so slow
/// HTTP edits or Discord 429 retry sleeps never block `events.recv()` or `❌` cancellation.
struct ScreenUpdater {
    tx: Option<tokio::sync::watch::Sender<Option<Vec<String>>>>,
    task: tokio::task::JoinHandle<(LiveReply, Vec<String>)>,
}

impl ScreenUpdater {
    fn start(
        http: Arc<Http>,
        screen: &mut Screen,
        placeholder_reply: LiveReply,
        cancel: CancellationToken,
    ) -> Self {
        let (tx, mut rx) = tokio::sync::watch::channel::<Option<Vec<String>>>(None);
        let mut reply = std::mem::replace(&mut screen.reply, placeholder_reply);
        let mut shown = std::mem::take(&mut screen.shown);
        let message_ids = screen.message_ids.clone();
        let task = tokio::spawn(async move {
            loop {
                let changed = tokio::select! {
                    () = cancel.cancelled() => break,
                    res = rx.changed() => res,
                };
                if changed.is_err() {
                    break;
                }
                let Some(parts) = rx.borrow_and_update().clone() else {
                    continue;
                };
                if parts == shown {
                    continue;
                }
                let res = tokio::select! {
                    () = cancel.cancelled() => break,
                    res = reply.show(&http, &parts) => res,
                };
                match res {
                    Ok(()) => {
                        shown = parts;
                        *message_ids.lock().unwrap_or_else(|e| e.into_inner()) =
                            reply.message_ids();
                    }
                    Err(err) => {
                        if crate::util::reply::is_already_deleted(&err) {
                            warn!(
                                "reply placeholder was deleted (10008); resetting live reply: {err:#}"
                            );
                            reply.reset();
                            shown.clear();
                            *message_ids.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
                        } else {
                            warn!("couldn't update live reply during stream: {err:#}");
                        }
                    }
                }
            }
            (reply, shown)
        });
        Self { tx: Some(tx), task }
    }

    fn push(&self, screen: &Screen) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Some(screen.render_parts()));
        }
    }

    async fn finish(mut self, screen: &mut Screen) {
        self.tx.take();
        if let Ok((reply, shown)) = self.task.await {
            screen.reply = reply;
            screen.shown = shown;
        }
    }
}

/// The reply's first look, before any slow work: no text, just the Thinking status.
pub(super) fn placeholder() -> Vec<String> {
    render("", None, Some(&activity_status(&Activity::Thinking)))
}

/// Keeps `note` in `notes`. A note arrives again each time it grows, so one that starts
/// with the last one replaces it.
fn add_note(notes: &mut Vec<String>, note: &str) {
    match notes.last_mut() {
        Some(last) if note.starts_with(last.as_str()) => *last = note.to_string(),
        _ => notes.push(note.to_string()),
    }
}

/// Whether `provider`'s [`ChatEvent::Progress`] notes can hold user-facing answer text
/// when the model writes nothing after them (Claude's `display: "updates"`). Gemini's
/// `thought_summary` is internal chain-of-thought for the live status line only.
fn keeps_unanswered_notes(provider_name: &str) -> bool {
    provider_name == "claude"
}

/// Whether `line` opens a fenced code block (3+ backticks with no backticks in the info
/// string, so inline spans like ```` ```code``` ```` stay regular text).
fn opens_code_fence(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("```")
        .is_some_and(|rest| !rest.trim_start_matches('`').contains('`'))
}

/// Whether `line` closes a fenced code block (3+ backticks and only whitespace after).
fn closes_code_fence(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("```")
        .is_some_and(|rest| rest.trim_start_matches('`').trim().is_empty())
}

/// Formats intermediate tool-round narration as compact Discord `-# ` subtext lines,
/// leaving fenced code blocks intact so they aren't corrupted into `-# ``` `.
fn format_preamble(entries: &[String]) -> String {
    let mut lines = Vec::new();
    for entry in entries {
        let mut in_fence = false;
        for line in entry.lines() {
            if in_fence {
                lines.push(line.to_string());
                if closes_code_fence(line) {
                    in_fence = false;
                }
                continue;
            }
            if opens_code_fence(line) {
                in_fence = true;
                lines.push(line.to_string());
                continue;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("-# ") {
                lines.push(trimmed.to_string());
            } else {
                lines.push(format!("-# {trimmed}"));
            }
        }
        if in_fence {
            lines.push("```".to_string());
        }
    }
    lines.join("\n")
}

/// Resolves the final answer body once streaming finishes: promotes the last preamble chunk
/// when the final round wrote nothing (so a real pre-tool answer isn't trapped in `-# `),
/// then appends any unanswered Claude progress notes.
fn finalize_text(
    preamble: &mut Vec<String>,
    text: &mut String,
    unanswered: &[String],
    tool_posted: bool,
) {
    // When a tool (e.g. a voice message) already posted the reply and the final round wrote
    // nothing, clear any pre-tool narration too so the placeholder is cleanly deleted.
    if text.trim().is_empty() && tool_posted {
        preamble.clear();
        return;
    }
    // If the final round wrote nothing after a tool call (e.g. the model stated its answer
    // right before saving a memory or generating a file), promote the last preamble chunk
    // back to full body size before applying trailing progress notes.
    if text.trim().is_empty()
        && let Some(last) = preamble.pop()
    {
        *text = last;
    }
    // Claude Opus 5.5 turns text written right before a tool call into a progress note,
    // even when it's the answer ("My pick is…", then a tool to remember it). Notes with
    // nothing written after them stay in the reply, unless a tool's message (like a voice
    // message) was the whole answer.
    *text = with_notes(text, unanswered);
}

/// Combines muted `-# ` preamble lines with the full-size current/final round text.
fn compose_text(preamble: &[String], body: &str) -> String {
    let prefix = format_preamble(preamble);
    let body = body.trim_start_matches('\n');
    match (prefix.is_empty(), body.trim().is_empty()) {
        (true, _) => body.to_string(),
        (false, true) => prefix,
        (false, false) => format!("{prefix}\n\n{body}"),
    }
}

/// `text` with `notes` after it, a paragraph each.
fn with_notes(text: &str, notes: &[String]) -> String {
    if notes.is_empty() {
        return text.to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(text.trim_end());
    }
    parts.extend(notes.iter().map(|n| n.trim()).filter(|n| !n.is_empty()));
    parts.join("\n\n")
}

fn is_bare_formatting(s: &str) -> bool {
    s.trim()
        .chars()
        .all(|c| matches!(c, '*' | '_' | '`') || c.is_whitespace())
}

fn strip_trailing_bare_marker(mut s: &str) -> &str {
    loop {
        s = s.trim();
        if s.is_empty() || is_bare_formatting(s) {
            return "";
        }
        if let Some(ws) = s.rfind(char::is_whitespace) {
            let ws_len = s[ws..].chars().next().map_or(0, char::len_utf8);
            let tail = &s[ws + ws_len..];
            if !tail.is_empty() && tail.chars().all(|c| matches!(c, '*' | '_')) {
                s = &s[..ws];
                continue;
            }
        }
        break;
    }
    s.trim()
}

/// Extracts the latest section of a streaming progress note. Gemini accumulates multiple
/// `**Heading**\n\nBody` sections into one growing thought summary; taking the last
/// heading (or last non-empty paragraph when that section or note exceeds `NOTE_LENGTH`)
/// keeps `-# 💬 …` live instead of freezing on the first 190 characters, while keeping
/// short multi-line progress updates intact and ignoring bare formatting tokens (`**`, `*`, `_`).
fn latest_progress_snippet(note: &str) -> &str {
    let cleaned = strip_trailing_bare_marker(note);
    if cleaned.is_empty() {
        return "";
    }
    if let Some(idx) = cleaned.rfind("\n**") {
        let section = strip_trailing_bare_marker(&cleaned[idx + 1..]);
        if !section.is_empty() {
            if section.chars().count() <= NOTE_LENGTH {
                return section;
            }
            if let Some(last) = section
                .rsplit("\n\n")
                .map(strip_trailing_bare_marker)
                .find(|p| !p.is_empty())
            {
                return last;
            }
            return section;
        }
    }
    if cleaned.chars().count() > NOTE_LENGTH
        && let Some(last) = cleaned
            .rsplit("\n\n")
            .map(strip_trailing_bare_marker)
            .find(|p| !p.is_empty())
    {
        return last;
    }
    cleaned
}

/// The messages to show: the text split to fit, with the note and the status as the last
/// lines.
fn render(text: &str, note: Option<&str>, status: Option<&str>) -> Vec<String> {
    let text = discord_links(text);
    // Every part but the last fills a whole message; the last keeps room for the lines below.
    let mut parts = split_message(&text, DISCORD_LIMIT);
    if let Some(last) = parts.pop() {
        parts.extend(split_message(&last, DISCORD_LIMIT - STATUS_ROOM));
    }
    // Each is cut to fit, so the last message stays under Discord's limit.
    let mut lines = Vec::new();
    if let Some(note) = note {
        // One line: a note's own line breaks would end the small `-#` text.
        let latest = latest_progress_snippet(note);
        let note = latest.split_whitespace().collect::<Vec<_>>().join(" ");
        if !note.is_empty() {
            lines.push(format!("-# 💬 {}", shorten(&note, NOTE_LENGTH)));
        }
    }
    if let Some(status) = status {
        for status_line in status.lines().map(str::trim).filter(|l| !l.is_empty()) {
            lines.push(format!("-# {}", shorten(status_line, STATUS_LENGTH)));
        }
    }
    if !lines.is_empty() {
        let line = lines.join("\n");
        match parts.last_mut() {
            Some(last) => {
                // While code streams, the block is still open: close it, or the lines
                // below would show as code.
                *last = close_code_block(last);
                last.push('\n');
                last.push_str(&line);
            }
            None => parts.push(line),
        }
    }
    parts
}

fn activity_status(activity: &Activity) -> String {
    match activity {
        Activity::Thinking => "💭 Thinking…".to_string(),
        Activity::SearchingWeb => "🔎 Searching the web…".to_string(),
        Activity::Searching(query) => format!("🔎 Searching “{}”…", shorten(query, 60)),
        Activity::Reading(site) => format!("📖 Reading {site}…"),
        Activity::RunningCode => "🐍 Running code…".to_string(),
        Activity::Writing => "✍️ Writing…".to_string(),
    }
}

/// Formats an activity status line, appending elapsed time + `(❌ to stop)` once a
/// non-writing activity (thinking, web search, reading, code execution) runs for >= 5s.
fn format_activity_status(activity: &Activity, elapsed: Option<Duration>) -> String {
    let base = activity_status(activity);
    if matches!(activity, Activity::Writing) {
        return base;
    }
    let suffix = match elapsed {
        Some(d) if d >= Duration::from_secs(5) => {
            format!(" · {} (❌ to stop)", format_elapsed(d))
        }
        _ => String::new(),
    };
    if suffix.is_empty() {
        return base;
    }
    let max_base = STATUS_LENGTH.saturating_sub(suffix.chars().count()).max(12);
    format!("{}{suffix}", shorten(&base, max_base))
}

/// The status line when the answer failed: what happened in plain words and what to do,
/// not the provider's error (that goes to the log). The failed turn is saved, so 🔁 retries.
fn friendly_error(err: &anyhow::Error) -> String {
    let text = format!("{err:#}").to_lowercase();
    let what = if text.contains("declined to answer") || text.contains("refus") {
        "I can't answer that one."
    } else if text.contains("kept calling tools") || text.contains("kept pausing") {
        "I got stuck going round in circles. 🔁 to try again."
    } else if text.contains("out of credit")
        || text.contains("insufficient")
        || text.contains("billing")
        || text.contains("quota")
    {
        "The AI is out of credit this month. 🔁 later to try again."
    } else if text.contains("timed out") || text.contains("timeout") {
        "That took too long and timed out. 🔁 to try again."
    } else if text.contains("overloaded")
        || text.contains("stream ended")
        || text.contains("answered 5")
        || text.contains("answered 429")
        || text.contains("connect")
    {
        "The AI is overloaded right now. 🔁 in a minute to try again."
    } else {
        "Something went wrong (it's logged). 🔁 to try again."
    };
    format!("⚠️ {what}")
}

/// Appends a status notice without clobbering an existing error or stopped line.
fn append_status(status: &mut Option<String>, notice: &str) {
    match status {
        Some(existing) if !existing.trim().is_empty() => {
            existing.push('\n');
            existing.push_str(notice);
        }
        _ => *status = Some(notice.to_string()),
    }
}

/// Formats elapsed tool runtime cleanly (`5s`, `45s`, `1m`, `1m 15s`).
fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// Formats a tool status line with optional multi-tool `(i/n)` prefix and elapsed timer +
/// `(❌ to stop)` hint once the tool has been running for at least 5 seconds.
fn format_tool_status(base: &str, index: usize, total: usize, elapsed: Option<Duration>) -> String {
    let prefix = if total > 1 {
        format!("({}/{}) ", index + 1, total)
    } else {
        String::new()
    };
    let suffix = match elapsed {
        Some(d) if d >= Duration::from_secs(5) => {
            format!(" · {} (❌ to stop)", format_elapsed(d))
        }
        _ => String::new(),
    };
    let max_base = STATUS_LENGTH
        .saturating_sub(prefix.chars().count() + suffix.chars().count())
        .max(12);
    format!("{prefix}{}{suffix}", shorten(base, max_base))
}

/// Formats a coalesced status line for a parallel batch of `batch_len` read-only tools.
fn format_batch_tool_status(
    first_base: &str,
    start_idx: usize,
    batch_len: usize,
    total: usize,
    elapsed: Option<Duration>,
) -> String {
    if batch_len <= 1 {
        return format_tool_status(first_base, start_idx, total, elapsed);
    }
    let prefix = if total > batch_len {
        format!("({}–{}/{}) ", start_idx + 1, start_idx + batch_len, total)
    } else {
        String::new()
    };
    let suffix = match elapsed {
        Some(d) if d >= Duration::from_secs(5) => {
            format!(" · {} (❌ to stop)", format_elapsed(d))
        }
        _ => String::new(),
    };
    let trimmed = first_base.trim_end_matches('…').trim_end();
    let combined = format!("{trimmed} (+{} more)…", batch_len - 1);
    let max_base = STATUS_LENGTH
        .saturating_sub(prefix.chars().count() + suffix.chars().count())
        .max(12);
    format!("{prefix}{}{suffix}", shorten(&combined, max_base))
}

fn tool_concurrency(
    owners: &HashMap<&'static str, Arc<dyn Feature>>,
    name: &str,
    args: &serde_json::Value,
) -> ToolConcurrency {
    owners
        .get(name)
        .map_or(ToolConcurrency::Mutating, |feature| {
            feature.tool_concurrency(name, args)
        })
}

/// The status line while a tool runs: the label its feature gives it
/// ([`Feature::dynamic_tool_status`]), or the tool's name as words.
fn tool_status(
    owners: &HashMap<&'static str, Arc<dyn Feature>>,
    name: &str,
    args: &serde_json::Value,
) -> String {
    match owners
        .get(name)
        .and_then(|feature| feature.dynamic_tool_status(name, args))
    {
        Some(label) => label,
        None => plain_tool_status(name),
    }
}

/// "read_recent_messages" → "🔧 Read recent messages…"
fn plain_tool_status(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    let label: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    };
    format!("🔧 {label}…")
}

/// Runs the whole answer. Never fails: problems end up in [`Outcome::end`] and on screen.
pub async fn run(ctx: &BotCtx, provider: &dyn ChatProvider, job: Job) -> Outcome {
    let mut screen = Screen {
        reply: job.reply,
        preamble: Vec::new(),
        text: String::new(),
        note: None,
        unanswered: Vec::new(),
        status: Some(activity_status(&Activity::Thinking)),
        shown: Vec::new(),
        message_ids: job.message_ids,
        emoji: emoji::codes(ctx, job.asker.guild),
        tool_files: Vec::new(),
    };
    let result = stream_answer(
        ctx,
        provider,
        &job.asker,
        job.input,
        job.full_history.as_ref(),
        &job.cancel,
        &mut screen,
    )
    .await;

    // The files the model made with code.
    let mut made = Vec::new();
    let (end, written) = match result {
        Ok(Some((done, rounds, files))) => {
            made = files;
            let tool_posted = !job.asker.posted.ids().is_empty();
            finalize_text(
                &mut screen.preamble,
                &mut screen.text,
                &screen.unanswered,
                tool_posted,
            );
            screen.note = None;
            screen.status = None;
            // A tool's message (like a voice message) can be the whole answer: then the
            // text message goes away.
            if screen.is_empty() && made.is_empty() && screen.tool_files.is_empty() && !tool_posted
            {
                screen.text = EMPTY_ANSWER.to_string();
            }
            let written = Written {
                provider: provider.name().to_string(),
                model: done.model.unwrap_or_else(|| provider.model().to_string()),
                continuation_id: done.continuation,
                native_json: serde_json::to_string(&rounds).ok(),
            };
            (End::Finished, Some(written))
        }
        Ok(None) => {
            screen.note = None;
            screen.status = Some("⏹️ Stopped · ❌ again removes this, 🔁 retries".into());
            (End::Stopped, None)
        }
        Err(err) => {
            screen.note = None;
            screen.status = Some(friendly_error(&err));
            (End::Failed(err), None)
        }
    };
    // Also when the answer stopped or failed: a picture that was drawn is still shown.
    if let Err(err) = attach_files(ctx, provider, &mut screen, &made).await {
        warn!("couldn't attach the answer's files: {err:#}");
        append_status(&mut screen.status, "⚠️ Some files couldn't be attached.");
    }
    let show_result = match screen.show(ctx).await {
        Err(err) if crate::util::reply::is_already_deleted(&err) => {
            warn!("final reply target was deleted (10008); sending fresh reply: {err:#}");
            screen.reply.reset();
            screen.shown.clear();
            screen.show(ctx).await
        }
        other => other,
    };
    let end = match (show_result, end) {
        (Err(err), End::Finished) => End::Failed(err.context("showing the answer")),
        (_, end) => end,
    };
    if matches!(end, End::Finished) && !screen.reply.message_ids().is_empty() {
        let link_rows = page_link_buttons(&screen.composed_text());
        if !link_rows.is_empty()
            && let Err(err) = screen.reply.set_components(&ctx.http, link_rows).await
        {
            warn!("couldn't attach page link buttons: {err:#}");
        }
    }
    let mut message_ids = screen.reply.message_ids();
    message_ids.extend(job.asker.posted.ids());
    // Saved for history as clean final text (without `-# ` preamble markup), so her
    // earlier answers show her the codes, not `:name:`, and don't teach her to emit `-# `.
    let raw_saved = if screen.text.trim().is_empty() {
        screen.preamble.join("\n\n")
    } else {
        screen.text.clone()
    };
    let text = emoji::with_codes(&raw_saved, &screen.emoji);
    let mut notes = job.asker.posted.texts();
    notes.extend(screen.tool_files.iter().map(|file| file.note.clone()));
    Outcome {
        text: with_posted(&text, &notes),
        written,
        message_ids,
        end,
    }
}

/// The answer's text for the history, with what the tools' messages and files said after it.
pub(super) fn with_posted(text: &str, posted: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(text.trim_end().to_string());
    }
    parts.extend(posted.iter().cloned());
    parts.join("\n\n")
}

type Finished = (Done, Vec<NativeRound>, Vec<GeneratedFile>);

/// Streams rounds of model output until the model stops asking for tools. Returns `None`
/// when ❌ stopped it.
async fn stream_answer(
    ctx: &BotCtx,
    provider: &dyn ChatProvider,
    asker: &Asker,
    input: Input,
    full_history: Option<&(Vec<super::store::Turn>, bool)>,
    cancel: &CancellationToken,
    screen: &mut Screen,
) -> anyhow::Result<Option<Finished>> {
    let updater = ScreenUpdater::start(
        ctx.http.clone(),
        screen,
        LiveReply::new(asker.channel, Some(asker.message)),
        cancel.clone(),
    );
    let res = stream_answer_with_updater(
        ctx,
        provider,
        asker,
        input,
        full_history,
        cancel,
        screen,
        &updater,
    )
    .await;
    updater.finish(screen).await;
    res
}

#[allow(clippy::too_many_arguments)]
async fn stream_answer_with_updater(
    ctx: &BotCtx,
    provider: &dyn ChatProvider,
    asker: &Asker,
    mut input: Input,
    full_history: Option<&(Vec<super::store::Turn>, bool)>,
    cancel: &CancellationToken,
    screen: &mut Screen,
    updater: &ScreenUpdater,
) -> anyhow::Result<Option<Finished>> {
    let (tools, owners) = tools_for(ctx, asker, provider.opens_files());
    let mut rounds = Vec::new();
    let mut files = Vec::new();
    updater.push(screen);

    // One round more than `max_tool_rounds`: after the last round of tools she has to
    // answer without them.
    let max_rounds = super::chime::settings(ctx).max_tool_rounds;
    let mut round = 0usize;
    let mut retried_full = false;
    while round <= max_rounds {
        let request = ChatRequest {
            system: SYSTEM_PROMPT.to_string(),
            input: input.clone(),
            tools: tools.clone(),
            cache_key: match asker.guild {
                Some(guild) => format!("discord:guild:{guild}:{}", asker.channel),
                None => format!("discord:dm:{}", asker.channel),
            },
            job: "chat",
            answer_now: round == max_rounds,
        };
        let stream_res = tokio::select! {
            events = provider.stream(request) => events,
            () = cancel.cancelled() => return Ok(None),
        };
        let mut events = match stream_res {
            Ok(events) => events,
            Err(err) => {
                if round == 0
                    && !retried_full
                    && matches!(input, Input::After { .. })
                    && crate::ai::fallback::is_not_found(&err)
                    && let Some((chain, voice_available)) = full_history
                {
                    warn!(
                        "continuation missing upstream (404); rebuilding full history and retrying: {err:#}"
                    );
                    input =
                        super::history::build_full_input(ctx, provider, chain, *voice_available)
                            .await;
                    retried_full = true;
                    continue;
                }
                return Err(err);
            }
        };

        // A new round of text starts a new paragraph.
        let mut first_delta = true;
        let mut current_activity = Activity::Thinking;
        let mut activity_started = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut fallback_retry = false;
        let done = loop {
            tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                _ = tick.tick() => {
                    if !matches!(current_activity, Activity::Writing) {
                        let elapsed = activity_started.elapsed();
                        if elapsed >= Duration::from_secs(5) {
                            screen.status = Some(format_activity_status(
                                &current_activity,
                                Some(elapsed),
                            ));
                        }
                    }
                    updater.push(screen);
                }
                event = events.recv() => match event {
                    None => return Err(anyhow!("the model's stream closed early")),
                    Some(Err(err)) => {
                        if round == 0
                            && !retried_full
                            && matches!(input, Input::After { .. })
                            && crate::ai::fallback::is_not_found(&err)
                            && full_history.is_some()
                        {
                            warn!(
                                "continuation missing upstream (404) in stream; rebuilding full history and retrying: {err:#}"
                            );
                            fallback_retry = true;
                            break Done::default();
                        }
                        return Err(err);
                    }
                    Some(Ok(ChatEvent::TextDelta(delta))) => {
                        if first_delta && !screen.text.is_empty() && !screen.text.ends_with('\n') {
                            screen.text.push_str("\n\n");
                        }
                        first_delta = false;
                        screen.text.push_str(&delta);
                        // The text itself now says what's going on.
                        screen.note = None;
                        screen.unanswered.clear();
                        current_activity = Activity::Writing;
                        screen.status = Some(activity_status(&Activity::Writing));
                    }
                    Some(Ok(ChatEvent::Activity(activity))) => {
                        // Text written before a provider-side tool (search, reading, code)
                        // is intermediate narration — demote it to muted `-# ` subtext.
                        if matches!(
                            activity,
                            Activity::SearchingWeb
                                | Activity::Searching(_)
                                | Activity::Reading(_)
                                | Activity::RunningCode
                        ) {
                            screen.demote_to_preamble();
                            first_delta = true;
                        } else if activity != Activity::Writing {
                            first_delta = true;
                        }
                        if current_activity != activity {
                            current_activity = activity.clone();
                            activity_started = tokio::time::Instant::now();
                        }
                        screen.status = Some(format_activity_status(
                            &current_activity,
                            Some(activity_started.elapsed()),
                        ));
                    }
                    Some(Ok(ChatEvent::Progress(note))) => {
                        if keeps_unanswered_notes(provider.name()) {
                            add_note(&mut screen.unanswered, &note);
                        }
                        screen.note = Some(note);
                    }
                    Some(Ok(ChatEvent::Done(done))) => break done,
                },
            }
        };
        if fallback_retry && let Some((chain, voice_available)) = full_history {
            screen.preamble.clear();
            screen.text.clear();
            screen.note = None;
            screen.unanswered.clear();
            input = super::history::build_full_input(ctx, provider, chain, *voice_available).await;
            retried_full = true;
            continue;
        }
        files.extend(done.files.iter().cloned());
        if done.tool_calls.is_empty() {
            rounds.push(NativeRound {
                output: done.native.clone(),
                results: Vec::new(),
                setup: done.setup.clone(),
            });
            return Ok(Some((done, rounds, files)));
        }
        if round == max_rounds {
            // Asked to answer now and called tools anyway.
            break;
        }

        // Any text written before calling tools is intermediate narration: demote it to
        // muted `-# ` subtext before the tool status appears.
        screen.demote_to_preamble();

        // Run contiguous read-only tool calls in parallel (cap 6) and mutating calls sequentially,
        // preserving exact `done.tool_calls` result ordering.
        let mut results = Vec::with_capacity(done.tool_calls.len());
        let total_calls = done.tool_calls.len();
        let batches = partition_tool_batches(&done.tool_calls, |call| {
            tool_concurrency(&owners, &call.name, &call.args)
        });
        let mut offset_base = 0usize;
        for (kind, batch) in batches {
            let batch_len = batch.len();
            if kind == ToolConcurrency::ReadOnly && batch_len > 1 {
                let first_base = tool_status(&owners, &batch[0].name, &batch[0].args);
                screen.status = Some(format_batch_tool_status(
                    &first_base,
                    offset_base,
                    batch_len,
                    total_calls,
                    None,
                ));
                updater.push(screen);
                let started = tokio::time::Instant::now();
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await;
                let tools_ref = &tools;
                let owners_ref = &owners;
                let sem = Semaphore::new(MAX_CONCURRENT_READONLY_TOOLS);
                let sem_ref = &sem;
                let batch_fut = join_all(batch.iter().enumerate().map(|(i, call)| async move {
                    let _permit = sem_ref.acquire().await.ok();
                    (i, run_tool(ctx, asker, tools_ref, owners_ref, call).await)
                }));
                tokio::pin!(batch_fut);
                let indexed = loop {
                    tokio::select! {
                        replies = &mut batch_fut => break replies,
                        () = cancel.cancelled() => return Ok(None),
                        _ = tick.tick() => {
                            let elapsed = started.elapsed();
                            if elapsed >= Duration::from_secs(5) {
                                screen.status = Some(format_batch_tool_status(
                                    &first_base,
                                    offset_base,
                                    batch_len,
                                    total_calls,
                                    Some(elapsed),
                                ));
                                updater.push(screen);
                            }
                        }
                    }
                };
                for (i, reply) in indexed {
                    let call = &batch[i];
                    screen.tool_files.extend(reply.files);
                    results.push(ToolOutput {
                        call_id: call.id.clone(),
                        output: reply.text,
                        images: reply.images,
                        files: reply.opened,
                    });
                }
            } else {
                for (i, call) in batch.iter().enumerate() {
                    let idx = offset_base + i;
                    let base = tool_status(&owners, &call.name, &call.args);
                    screen.status = Some(format_tool_status(&base, idx, total_calls, None));
                    updater.push(screen);
                    let started = tokio::time::Instant::now();
                    let mut tick = tokio::time::interval(Duration::from_secs(5));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    // Consume the immediate t=0 tick so the first update fires at 5s.
                    tick.tick().await;
                    let tool_fut = run_tool(ctx, asker, &tools, &owners, call);
                    tokio::pin!(tool_fut);
                    let reply = loop {
                        tokio::select! {
                            reply = &mut tool_fut => break reply,
                            () = cancel.cancelled() => return Ok(None),
                            _ = tick.tick() => {
                                let elapsed = started.elapsed();
                                if elapsed >= Duration::from_secs(5) {
                                    screen.status = Some(format_tool_status(
                                        &base,
                                        idx,
                                        total_calls,
                                        Some(elapsed),
                                    ));
                                    updater.push(screen);
                                }
                            }
                        }
                    };
                    screen.tool_files.extend(reply.files);
                    results.push(ToolOutput {
                        call_id: call.id.clone(),
                        output: reply.text,
                        images: reply.images,
                        files: reply.opened,
                    });
                }
            }
            offset_base += batch_len;
        }
        if round + 1 == max_rounds {
            last_tools(&mut results);
        }
        screen.status = Some(activity_status(&Activity::Thinking));
        input = next_input(provider, input, &done, &results);
        rounds.push(NativeRound {
            output: done.native,
            results,
            setup: done.setup,
        });
        round += 1;
    }
    Err(anyhow!(
        "the model kept calling tools ({max_rounds} rounds)"
    ))
}

/// Whether `send_voice_message` is available where `asker` is.
pub(super) fn has_voice_tool(ctx: &BotCtx, asker: &Asker) -> bool {
    ctx.tool_owner("send_voice_message", asker.guild, asker.channel)
        .is_some()
}

/// Applies provider-specific tool overrides: only a model that opens files itself (Gemini)
/// gets `get_message` with `open_files`.
pub(crate) fn apply_provider_tool_overrides(tools: &mut [ToolDef], opens_files: bool) {
    if let Some(tool) = tools.iter_mut().find(|t| t.name == "get_message") {
        *tool = super::tools::get_message_def(opens_files);
    }
}

/// The tools of every feature enabled where the asker is, and which feature owns each.
pub(super) fn tools_for(
    ctx: &BotCtx,
    asker: &Asker,
    opens_files: bool,
) -> (Vec<ToolDef>, HashMap<&'static str, Arc<dyn Feature>>) {
    let mut tools = Vec::new();
    let mut owners = HashMap::new();
    for feature in ctx.features.iter() {
        if !ctx.allows(feature.name(), asker.guild, asker.channel) {
            continue;
        }
        for tool in feature.tools_for_provider(opens_files) {
            owners.insert(tool.name, feature.clone());
            tools.push(tool);
        }
    }
    (tools, owners)
}

/// What the features enabled where the asker is add to the question (see
/// [`Feature::chat_context`]). A feature that fails is left out.
pub async fn context_for(ctx: &BotCtx, asker: &Asker, fresh: bool) -> Vec<String> {
    let mut texts = Vec::new();
    for feature in ctx.features.iter() {
        if !ctx.allows(feature.name(), asker.guild, asker.channel) {
            continue;
        }
        match feature.chat_context(ctx, asker, fresh).await {
            Ok(Some(text)) => texts.push(text),
            Ok(None) => {}
            Err(err) => warn!(
                feature = feature.name(),
                "couldn't add chat context: {err:#}"
            ),
        }
    }
    texts
}

/// Keeps only the fields declared in `tool.parameters["properties"]`, so a model call
/// can't smuggle hidden internal arguments (like `draw_picture`'s `job`, `quality` or
/// `post`, or `send_voice_message`'s `voice` or `reply`). Internal feature calls go
/// straight to `Feature::run_tool` and aren't affected.
pub(super) fn filter_tool_args(tool: &ToolDef, args: &serde_json::Value) -> serde_json::Value {
    let Some(allowed) = tool
        .parameters
        .get("properties")
        .and_then(serde_json::Value::as_object)
    else {
        return serde_json::json!({});
    };
    let Some(given) = args.as_object() else {
        return serde_json::json!({});
    };
    let filtered: serde_json::Map<String, serde_json::Value> = given
        .iter()
        .filter(|(key, _)| allowed.contains_key(*key))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    serde_json::Value::Object(filtered)
}

/// Validates that `args` is a JSON object (or `Null`, treated as `{}` for zero-argument
/// tools) and strips undeclared properties using `def`. Returns an explicit error string on
/// malformed `Value::String` or other non-object arguments so the tool is not executed.
pub(super) fn parse_object_args(
    tool_name: &str,
    args: &serde_json::Value,
    def: Option<&ToolDef>,
) -> std::result::Result<serde_json::Value, String> {
    let empty = serde_json::Value::Object(serde_json::Map::new());
    let object = match args {
        serde_json::Value::Object(_) => args,
        serde_json::Value::Null => &empty,
        serde_json::Value::String(raw) => {
            return Err(format!(
                "Error: invalid JSON arguments for `{tool_name}`: expected a JSON object, got malformed text: {}",
                shorten(raw, 200)
            ));
        }
        other => {
            return Err(format!(
                "Error: invalid JSON arguments for `{tool_name}`: expected a JSON object, got {other}"
            ));
        }
    };
    Ok(match def {
        Some(def) => filter_tool_args(def, object),
        None => serde_json::json!({}),
    })
}

/// Runs one tool call. Whatever happens, the model gets text back: the result or the error.
pub(super) async fn run_tool(
    ctx: &BotCtx,
    asker: &Asker,
    tools: &[ToolDef],
    owners: &HashMap<&'static str, Arc<dyn Feature>>,
    call: &ToolCall,
) -> ToolReply {
    let Some(feature) = owners.get(call.name.as_str()) else {
        return format!("Error: there is no tool named {}.", call.name).into();
    };
    let def = tools.iter().find(|t| t.name == call.name);
    let args = match parse_object_args(&call.name, &call.args, def) {
        Ok(args) => args,
        Err(err) => return err.into(),
    };
    match feature
        .run_tool_with_pictures(ctx, asker, &call.name, &args)
        .await
    {
        Ok(reply) => {
            info!(tool = call.name, "ran a chat tool");
            reply
        }
        Err(err) => {
            if !is_user_error(&err) {
                warn!(tool = call.name, "chat tool failed: {err:#}");
            }
            format!("Error: {err:#}").into()
        }
    }
}

/// Attaches the files tools made and the files the model made (downloaded first) to the
/// last message, and points the answer's `sandbox:` links at them.
async fn attach_files(
    ctx: &BotCtx,
    provider: &dyn ChatProvider,
    screen: &mut Screen,
    made: &[GeneratedFile],
) -> anyhow::Result<()> {
    let total_files = screen.tool_files.len() + made.len();
    if total_files == 0 {
        return Ok(());
    }
    let mut attachments = Vec::new();
    for file in screen.tool_files.iter_mut().take(MAX_FILES) {
        attachments.push((file.name.clone(), std::mem::take(&mut file.data)));
    }
    let room = MAX_FILES - attachments.len();
    let downloaded = try_join_all(made.iter().take(room).map(|file| async move {
        let data = provider.download_file(file).await?;
        Ok::<_, anyhow::Error>((file_name(&file.filename), data))
    }))
    .await?;
    attachments.extend(downloaded);
    if total_files > MAX_FILES {
        let skipped = total_files - MAX_FILES;
        append_status(
            &mut screen.status,
            &format!(
                "⚠️ Attached {MAX_FILES} of {total_files} files ({skipped} skipped; Discord limit is {MAX_FILES})."
            ),
        );
    }
    // A message can't be only files here: with no text and no status line, showing the
    // reply would delete its message. List the attached filenames & sizes instead of bare text.
    if screen.is_empty() && screen.status.is_none() {
        screen.text = format_attached_files(&attachments);
    }
    // Make sure the final text is on screen first: attaching edits the last message.
    screen.show(ctx).await?;
    let message = screen.reply.attach(&ctx.http, attachments).await?;
    let links: Vec<(String, String)> = message
        .attachments
        .iter()
        .map(|a| (a.filename.clone(), a.url.clone()))
        .collect();
    for entry in &mut screen.preamble {
        *entry = link_files(entry, &links);
    }
    screen.text = link_files(&screen.text, &links);
    Ok(())
}

/// Compact summary of attached filenames and sizes for file-only replies.
fn format_attached_files(files: &[(String, Vec<u8>)]) -> String {
    if files.is_empty() {
        return "Files attached.".to_string();
    }
    let items: Vec<String> = files
        .iter()
        .map(|(name, data)| format!("`{}` ({})", name.replace('`', "'"), format_size(data.len())))
        .collect();
    format!("📎 {}", items.join(", "))
}

fn format_size(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    }
}

/// The last part of a path, never empty: "/mnt/data/plot.png" → "plot.png".
fn file_name(path: &str) -> String {
    let name = path.replace('\\', "/");
    match name.rsplit('/').next() {
        Some(last) if !last.is_empty() => last.to_string(),
        _ => "file".to_string(),
    }
}

/// Replaces `sandbox:/mnt/data/plot.png` links with the Discord link of the attached file
/// of the same name. A name that matches no file (it wasn't attached) becomes the plain
/// file name, so nobody taps a link that goes nowhere; `[label](sandbox:…)` keeps its label.
fn link_files(text: &str, files: &[(String, String)]) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("sandbox:") {
        result.push_str(&rest[..start]);
        let link = &rest[start..];
        let end = link
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"'))
            .unwrap_or(link.len());
        let (link, after) = link.split_at(end);
        let name = file_name(link.trim_start_matches("sandbox:"));
        let matches: Vec<&(String, String)> = files.iter().filter(|(f, _)| *f == name).collect();
        match matches.as_slice() {
            [(_, url)] => {
                result.push_str(url);
                rest = after;
            }
            _ if result.ends_with("](") && after.starts_with(')') => {
                // "[label](sandbox:x.png)" → "label (x.png)"
                result.truncate(result.len() - 2);
                if let Some(open) = result.rfind('[') {
                    result.remove(open);
                }
                result.push_str(&format!(" ({name})"));
                rest = &after[1..];
            }
            _ => {
                result.push_str(&name);
                rest = after;
            }
        }
    }
    result.push_str(rest);
    result
}

/// Turns Slack-style links, `<https://example.com|the text>`, into Discord's masked links,
/// `[the text](<https://example.com>)`. Models sometimes write them (or copy them from wiki
/// markup), and Discord would show the `|text` as part of a broken link.
pub(super) fn discord_links(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        result.push_str(&rest[..start]);
        let link = &rest[start + 1..];
        let slack = link
            .find(['>', '<', '\n'])
            .filter(|&end| link.as_bytes()[end] == b'>')
            .and_then(|end| {
                let (url, label) = link[..end].split_once('|')?;
                let label = label.trim();
                let is_web = url.starts_with("https://") || url.starts_with("http://");
                (is_web && !url.contains(' ') && !label.is_empty()).then_some((url, label, end))
            });
        match slack {
            Some((url, label, end)) => {
                result.push_str(&format!("[{label}](<{url}>)"));
                rest = &link[end + 1..];
            }
            None => {
                result.push('<');
                rest = link;
            }
        }
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_tools_posted() {
        let voice = vec!["[Voice message] hi".to_string()];
        assert_eq!(with_posted("", &voice), "[Voice message] hi");
        assert_eq!(with_posted("Hey!\n", &voice), "Hey!\n\n[Voice message] hi");
        assert_eq!(with_posted("Hey!", &[]), "Hey!");
    }

    #[test]
    fn status_goes_under_the_text() {
        assert_eq!(render("", None, Some("💭 Thinking…")), ["-# 💭 Thinking…"]);
        assert_eq!(
            render("Hi", None, Some("✍️ Writing…")),
            ["Hi\n-# ✍️ Writing…"]
        );
        assert_eq!(render("Hi", None, None), ["Hi"]);

        let long = "word ".repeat(1000);
        let parts = render(&long, Some(&long), Some("✍️ Writing…"));
        assert!(parts.len() > 2);
        assert!(parts.iter().all(|p| p.chars().count() <= DISCORD_LIMIT));
        // Only the last part has the note and the status.
        assert_eq!(parts.iter().filter(|p| p.contains("-# ")).count(), 1);
        assert!(parts.last().unwrap().ends_with("-# ✍️ Writing…"));
        // The parts before the last one use the whole message.
        assert!(parts[0].chars().count() > DISCORD_LIMIT - STATUS_ROOM);
    }

    #[test]
    fn status_stays_out_of_an_open_code_block() {
        assert_eq!(
            render("```py\nx = 1", None, Some("✍️ Writing…")),
            ["```py\nx = 1\n```\n-# ✍️ Writing…"]
        );
        // A finished block is left alone, and so is the text when the status is gone.
        assert_eq!(
            render("```py\nx = 1\n```", None, Some("✍️ Writing…")),
            ["```py\nx = 1\n```\n-# ✍️ Writing…"]
        );
        assert_eq!(render("```py\nx = 1", None, None), ["```py\nx = 1"]);
    }

    #[test]
    fn placeholder_matches_the_first_render() {
        assert_eq!(placeholder(), ["-# 💭 Thinking…"]);
    }

    #[test]
    fn notes_nothing_followed_stay_in_the_answer() {
        let mut notes = Vec::new();
        add_note(&mut notes, "Let me");
        add_note(&mut notes, "Let me look.");
        add_note(&mut notes, "My pick is pensivesnail.");
        assert_eq!(notes, ["Let me look.", "My pick is pensivesnail."]);
        assert_eq!(
            with_notes("Checking the emoji.", &notes[1..]),
            "Checking the emoji.\n\nMy pick is pensivesnail."
        );
        assert_eq!(with_notes("", &notes[1..]), "My pick is pensivesnail.");
        assert_eq!(with_notes("Hi\n", &[]), "Hi\n");
    }

    #[test]
    fn progress_note_goes_above_the_status() {
        assert_eq!(
            render(
                "",
                Some("Found it.\n\nNow checking"),
                Some("🔧 Read recent messages…")
            ),
            ["-# 💬 Found it. Now checking\n-# 🔧 Read recent messages…"]
        );
    }

    #[test]
    fn web_status_names_what_she_looks_at() {
        assert_eq!(
            activity_status(&Activity::Searching("dino decks 2017".into())),
            "🔎 Searching “dino decks 2017”…"
        );
        assert_eq!(
            activity_status(&Activity::Reading("ygoprodeck.com".into())),
            "📖 Reading ygoprodeck.com…"
        );
    }

    #[test]
    fn tool_labels() {
        assert_eq!(
            plain_tool_status("read_recent_messages"),
            "🔧 Read recent messages…"
        );
    }

    #[test]
    fn slack_links_become_masked_links() {
        assert_eq!(
            discord_links(
                "From the <https://wowpedia.fandom.com/wiki/Summon_Dreadsteed|Dreadsteed of Xoroth> quest."
            ),
            "From the [Dreadsteed of Xoroth](<https://wowpedia.fandom.com/wiki/Summon_Dreadsteed>) quest."
        );
        // Plain and unfinished links, mentions and comparisons stay as they are.
        for text in [
            "<https://example.com> and <@123>",
            "a <b and c> d",
            "<https://example.com|Exam",
            "<https://example.com|>",
            "x < y | z > w",
        ] {
            assert_eq!(discord_links(text), text);
        }
        assert_eq!(
            render("<https://a.com|A>", None, None),
            ["[A](<https://a.com>)"]
        );
    }

    #[test]
    fn sandbox_links_point_at_attachments() {
        let files = vec![
            ("plot.png".to_string(), "https://cdn/plot.png".to_string()),
            ("a.csv".to_string(), "https://cdn/1/a.csv".to_string()),
            ("a.csv".to_string(), "https://cdn/2/a.csv".to_string()),
        ];
        assert_eq!(
            link_files(
                "See [plot](sandbox:/mnt/data/plot.png) and (sandbox:/mnt/data/a.csv).",
                &files
            ),
            "See [plot](https://cdn/plot.png) and (a.csv)."
        );
        // A file that wasn't attached: no dead link, the label and name stay.
        assert_eq!(
            link_files("Here: [the chart](sandbox:/mnt/data/missing.png).", &files),
            "Here: the chart (missing.png)."
        );
        assert_eq!(link_files("no links", &files), "no links");
        assert_eq!(file_name("sandbox:/mnt/data/"), "file");
    }

    #[test]
    fn filter_tool_args_drops_undeclared_internal_fields() {
        let draw = ToolDef {
            name: "draw_picture",
            description: "",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string"},
                    "shape": {"type": "string"}
                }
            }),
        };
        let smuggled = serde_json::json!({
            "prompt": "a cat",
            "shape": "square",
            "job": "game_art",
            "quality": "max",
            "post": false,
        });
        assert_eq!(
            filter_tool_args(&draw, &smuggled),
            serde_json::json!({"prompt": "a cat", "shape": "square"})
        );

        let voice = ToolDef {
            name: "send_voice_message",
            description: "",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "script": {"type": "string"}
                }
            }),
        };
        let smuggled_voice = serde_json::json!({
            "script": "hello",
            "voice": "gamemaker",
            "reply": false,
        });
        assert_eq!(
            filter_tool_args(&voice, &smuggled_voice),
            serde_json::json!({"script": "hello"})
        );

        // Non-object args become an empty object.
        assert_eq!(
            filter_tool_args(&voice, &serde_json::json!("oops")),
            serde_json::json!({})
        );
    }

    #[test]
    fn preamble_formats_as_compact_subtext_above_final_answer() {
        assert_eq!(format_preamble(&[]), "");
        assert_eq!(compose_text(&[], "Final answer."), "Final answer.");

        let steps = vec![
            "Let me pull up routine #2 first.".to_string(),
            "Found routine #2.\n\nUpdating it in place now.".to_string(),
            "-# Already muted line.".to_string(),
        ];
        assert_eq!(
            format_preamble(&steps),
            "-# Let me pull up routine #2 first.\n\
             -# Found routine #2.\n\
             -# Updating it in place now.\n\
             -# Already muted line."
        );
        assert_eq!(
            compose_text(&steps, "\nDone — Routine #2 is updated."),
            "-# Let me pull up routine #2 first.\n\
             -# Found routine #2.\n\
             -# Updating it in place now.\n\
             -# Already muted line.\n\n\
             Done — Routine #2 is updated."
        );
        // While a tool is running before the next round starts, only the preamble shows.
        assert_eq!(
            compose_text(&steps[..1], ""),
            "-# Let me pull up routine #2 first."
        );
        // Works cleanly with render() and status line.
        assert_eq!(
            render(
                &compose_text(&steps[..1], ""),
                None,
                Some("🗓️ Updating a routine…")
            ),
            ["-# Let me pull up routine #2 first.\n-# 🗓️ Updating a routine…"]
        );
    }

    #[test]
    fn format_preamble_keeps_fenced_code_blocks_intact() {
        let entry = "Checking this code:\n```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```\nRunning now.\n```inline```";
        assert_eq!(
            format_preamble(&[entry.to_string()]),
            "-# Checking this code:\n\
             ```rust\n\
             fn main() {\n\n    println!(\"hi\");\n\
             }\n\
             ```\n\
             -# Running now.\n\
             -# ```inline```"
        );

        // An unclosed fence in a preamble is closed so later text isn't swallowed into code.
        let unclosed = vec![
            "Draft:\n```py\nx = 1".to_string(),
            "Checking output.".to_string(),
        ];
        assert_eq!(
            format_preamble(&unclosed),
            "-# Draft:\n```py\nx = 1\n```\n-# Checking output."
        );
    }

    #[test]
    fn finalize_text_promotes_preamble_before_trailing_notes() {
        assert!(keeps_unanswered_notes("claude"));
        assert!(!keeps_unanswered_notes("gemini"));
        assert!(!keeps_unanswered_notes("openai"));

        // Pre-tool answer is promoted out of preamble even when a Claude progress note follows.
        let mut preamble = vec!["First step.".to_string(), "Here is the answer.".to_string()];
        let mut text = String::new();
        finalize_text(
            &mut preamble,
            &mut text,
            &["Saved to memory.".into()],
            false,
        );
        assert_eq!(preamble, ["First step."]);
        assert_eq!(text, "Here is the answer.\n\nSaved to memory.");

        // Gemini has no unanswered notes, so only the real pre-tool answer is promoted.
        let mut preamble = vec!["Here is the answer.".to_string()];
        let mut text = String::new();
        finalize_text(&mut preamble, &mut text, &[], false);
        assert!(preamble.is_empty());
        assert_eq!(text, "Here is the answer.");

        // With no preamble, Claude's unanswered note still becomes the reply.
        let mut preamble = Vec::new();
        let mut text = String::new();
        finalize_text(
            &mut preamble,
            &mut text,
            &["My pick is pensivesnail.".into()],
            false,
        );
        assert_eq!(text, "My pick is pensivesnail.");

        // When a tool already posted the reply (e.g. voice message), clear preamble too so
        // the placeholder is deleted instead of leaving stray pre-tool narration.
        let mut preamble = vec!["Recording now.".to_string()];
        let mut text = String::new();
        finalize_text(&mut preamble, &mut text, &["Done.".into()], true);
        assert!(preamble.is_empty());
        assert!(text.is_empty());
        assert_eq!(
            render(&compose_text(&preamble, &text), None, None),
            Vec::<String>::new()
        );
    }

    #[test]
    fn parse_object_args_rejects_malformed_strings_and_allows_null() {
        let def = ToolDef {
            name: "memory",
            description: "",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"}
                }
            }),
        };
        assert_eq!(
            parse_object_args(
                "memory",
                &serde_json::json!({"command": "view", "extra": 1}),
                Some(&def)
            ),
            Ok(serde_json::json!({"command": "view"}))
        );
        assert_eq!(
            parse_object_args("memory", &serde_json::Value::Null, Some(&def)),
            Ok(serde_json::json!({}))
        );
        let err =
            parse_object_args("memory", &serde_json::json!("{bad json"), Some(&def)).unwrap_err();
        assert!(err.contains("invalid JSON arguments for `memory`"), "{err}");
        assert!(err.contains("{bad json"), "{err}");
        assert!(parse_object_args("memory", &serde_json::json!([1, 2]), Some(&def)).is_err());
    }

    #[test]
    fn latest_progress_snippet_falls_back_to_last_paragraph_and_ignores_bare_markers() {
        // Long heading section (> NOTE_LENGTH) falls back to its latest paragraph.
        let filler = "x ".repeat(120);
        let note =
            format!("**Intro**\n\nOld\n\n**Big Heading**\n\n{filler}\n\nLatest short paragraph.");
        assert_eq!(latest_progress_snippet(&note), "Latest short paragraph.");

        // Bare formatting tokens are stripped/ignored mid-stream.
        assert_eq!(latest_progress_snippet("**"), "");
        assert_eq!(latest_progress_snippet("  *  "), "");
        assert_eq!(latest_progress_snippet("_"), "");
        assert_eq!(
            latest_progress_snippet("**Step 1**\n\nChecking logs\n\n**"),
            "**Step 1**\n\nChecking logs"
        );
        assert_eq!(
            latest_progress_snippet("**Step 1**\n\nChecking logs *"),
            "**Step 1**\n\nChecking logs"
        );
    }

    #[test]
    fn provider_tool_overrides_gate_open_files_on_selected_provider() {
        let mut tools = vec![super::super::tools::get_message_def(false)];
        apply_provider_tool_overrides(&mut tools, false);
        assert!(
            tools[0].parameters["properties"]
                .get("open_files")
                .is_none(),
            "non-file-opening providers must not see open_files"
        );

        apply_provider_tool_overrides(&mut tools, true);
        assert!(
            tools[0].parameters["properties"]
                .get("open_files")
                .is_some(),
            "file-opening providers should see open_files"
        );

        // Switching back to a non-file-opening provider strips open_files again.
        apply_provider_tool_overrides(&mut tools, false);
        assert!(
            tools[0].parameters["properties"]
                .get("open_files")
                .is_none(),
            "open_files must be stripped when opens_files is false"
        );
    }

    #[test]
    fn tool_status_formats_multi_tool_and_elapsed_timer() {
        assert_eq!(
            format_tool_status("🎨 Drawing (square)…", 0, 1, None),
            "🎨 Drawing (square)…"
        );
        assert_eq!(
            format_tool_status("🎨 Drawing (square)…", 0, 1, Some(Duration::from_secs(4))),
            "🎨 Drawing (square)…"
        );
        assert_eq!(
            format_tool_status("🎨 Drawing (square)…", 0, 1, Some(Duration::from_secs(5))),
            "🎨 Drawing (square)… · 5s (❌ to stop)"
        );
        assert_eq!(
            format_tool_status(
                "🐟 Reading reddit.com…",
                1,
                3,
                Some(Duration::from_secs(75))
            ),
            "(2/3) 🐟 Reading reddit.com… · 1m 15s (❌ to stop)"
        );
        assert_eq!(format_elapsed(Duration::from_secs(120)), "2m");
        // Even a very long base status keeps the elapsed timer and stop hint intact.
        let long = "x".repeat(120);
        let formatted = format_tool_status(&long, 0, 2, Some(Duration::from_secs(30)));
        assert!(formatted.starts_with("(1/2) "));
        assert!(formatted.ends_with(" · 30s (❌ to stop)"));
        assert!(formatted.chars().count() <= STATUS_LENGTH);
    }

    #[test]
    fn friendly_error_splits_timeout_from_overload_and_append_status_preserves_existing() {
        let timeout = friendly_error(&anyhow!("request timed out waiting for upstream"));
        assert!(timeout.contains("timed out"), "{timeout}");
        assert!(!timeout.contains("overloaded"), "{timeout}");

        let overloaded = friendly_error(&anyhow!("provider answered 429 overloaded"));
        assert!(overloaded.contains("overloaded"), "{overloaded}");

        let mut status = Some(timeout.clone());
        append_status(&mut status, "⚠️ Some files couldn't be attached.");
        let rendered = render("Answer", None, status.as_deref());
        assert_eq!(
            rendered,
            [format!(
                "Answer\n-# {timeout}\n-# ⚠️ Some files couldn't be attached."
            )]
        );
    }

    #[test]
    fn format_attached_files_lists_names_and_human_sizes() {
        let files = vec![
            ("plot.png".to_string(), vec![0u8; 2048]),
            ("notes.txt".to_string(), vec![0u8; 512]),
            ("video.mp4".to_string(), vec![0u8; 2 * 1024 * 1024]),
        ];
        assert_eq!(
            format_attached_files(&files),
            "📎 `plot.png` (2.0 KB), `notes.txt` (512 B), `video.mp4` (2.0 MB)"
        );
    }

    #[tokio::test]
    async fn input_after_404_falls_back_to_input_full_and_preserves_done_model() {
        use std::collections::VecDeque;

        use async_trait::async_trait;
        use tokio::sync::{broadcast, mpsc};
        use tokio_util::task::TaskTracker;
        use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};

        use crate::ai::fallback::ApiError;
        use crate::ai::{Ai, ChatRequest, Part, Role};
        use crate::core::Timers;
        use crate::core::config::Config;
        use crate::core::db::Db;
        use crate::core::gateway::Gateway;
        use crate::features::chat::store::{StoredPart, Turn};
        use crate::util::discord::{ApplicationId, ChannelId, Http, UserId};

        struct Mock404Provider {
            inputs: Mutex<Vec<Input>>,
            responses: Mutex<VecDeque<anyhow::Result<Vec<ChatEvent>>>>,
        }

        #[async_trait]
        impl ChatProvider for Mock404Provider {
            fn name(&self) -> &'static str {
                "gemini"
            }

            fn model(&self) -> &str {
                "gemini-4-neon"
            }

            async fn stream(
                &self,
                request: ChatRequest,
            ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
                self.inputs.lock().unwrap().push(request.input);
                let next = self.responses.lock().unwrap().pop_front().unwrap()?;
                let (tx, rx) = mpsc::channel(next.len().max(1));
                tokio::spawn(async move {
                    for ev in next {
                        let _ = tx.send(Ok(ev)).await;
                    }
                });
                Ok(rx)
            }

            async fn download_file(&self, _file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
                Ok(Vec::new())
            }
        }

        let db = Db::open_in_memory().await.unwrap();
        let features = Arc::new(crate::features::all());
        let (events, _) = broadcast::channel(8);
        let ctx = BotCtx {
            http: Arc::new(Http::new("Bot test".into())),
            cache: Arc::new(
                DefaultInMemoryCache::builder()
                    .resource_types(ResourceType::empty())
                    .build(),
            ),
            gateway: Arc::new(Gateway::new(Vec::new())),
            application_id: ApplicationId::new(1),
            commands: Arc::new(Vec::new()),
            db,
            config: Arc::new(Config::parse("").unwrap()),
            ai: Ai::default(),
            web: reqwest::Client::new(),
            events,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            timers: Timers::default(),
            features,
            bot_id: UserId::new(99),
            bot_name: "VivyTest".into(),
            app_owners: Arc::new(vec![UserId::new(1)]),
            started_at: chrono::Utc::now(),
        };

        let provider = Mock404Provider {
            inputs: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from([
                Err(anyhow::Error::new(ApiError {
                    provider: "gemini",
                    status: reqwest::StatusCode::NOT_FOUND,
                    message: "interaction expired".into(),
                })),
                Ok(vec![
                    ChatEvent::TextDelta("Recovered!".into()),
                    ChatEvent::Done(Done {
                        model: Some("gemini-helium".into()),
                        ..Done::default()
                    }),
                ]),
            ])),
        };

        let chain = vec![
            Turn {
                id: 1,
                parent_id: None,
                role: Role::User,
                author_id: 1,
                parts: vec![
                    StoredPart::Context {
                        text: "<vivy_self>curious</vivy_self>".into(),
                    },
                    StoredPart::Text {
                        text: "<user name=\"Cherry\" id=\"1\">hi</user>".into(),
                    },
                ],
                provider: None,
                model: None,
                continuation_id: None,
                native_json: None,
                channel_id: 10,
                started_at: None,
                error: None,
                created_at: 1,
            },
            Turn {
                id: 2,
                parent_id: Some(1),
                role: Role::Assistant,
                author_id: 99,
                parts: vec![StoredPart::Text {
                    text: "hello!".into(),
                }],
                provider: Some("gemini".into()),
                model: Some("gemini-4-neon".into()),
                continuation_id: Some("old-interaction".into()),
                native_json: None,
                channel_id: 10,
                started_at: None,
                error: None,
                created_at: 2,
            },
        ];

        let asker = Asker {
            user: UserId::new(1),
            guild: None,
            channel: ChannelId::new(10),
            message: MessageId::new(20),
            posted: Default::default(),
        };
        let initial_input = Input::After {
            continuation: "old-interaction".into(),
            new: vec![crate::ai::Turn {
                role: Role::User,
                parts: vec![Part::Text("follow up".into())],
            }],
        };
        let mut screen = Screen {
            reply: LiveReply::new(asker.channel, Some(asker.message)),
            preamble: Vec::new(),
            text: String::new(),
            note: None,
            unanswered: Vec::new(),
            status: None,
            shown: Vec::new(),
            message_ids: Arc::new(Mutex::new(Vec::new())),
            emoji: HashMap::new(),
            tool_files: Vec::new(),
        };
        let cancel = CancellationToken::new();
        let full_history = (chain, false);

        let (done, _rounds, _files) = stream_answer(
            &ctx,
            &provider,
            &asker,
            initial_input,
            Some(&full_history),
            &cancel,
            &mut screen,
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(done.model.as_deref(), Some("gemini-helium"));
        assert_eq!(screen.text, "Recovered!");
        let recorded = provider.inputs.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(matches!(recorded[0], Input::After { .. }));
        match &recorded[1] {
            Input::Full(turns) => {
                assert_eq!(turns.len(), 2);
                assert!(matches!(
                    &turns[0].parts[0],
                    Part::System(s) if s.contains("<vivy_self>curious</vivy_self>")
                ));
            }
            other => panic!("expected Input::Full on retry, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_answer_runs_readonly_batches_in_parallel_preserving_order() {
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{broadcast, mpsc};
        use tokio_util::task::TaskTracker;
        use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};

        use crate::ai::{Ai, ChatRequest, Part, Role};
        use crate::core::Timers;
        use crate::core::config::Config;
        use crate::core::db::Db;
        use crate::core::gateway::Gateway;
        use crate::util::discord::{ApplicationId, ChannelId, Http, UserId};

        struct SpyBatchFeature {
            active: AtomicUsize,
            max_active: AtomicUsize,
            log: Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl Feature for SpyBatchFeature {
            fn name(&self) -> &'static str {
                "spy_batch"
            }

            fn tools(&self) -> Vec<ToolDef> {
                vec![
                    ToolDef {
                        name: "ro_tool",
                        description: "",
                        parameters: serde_json::json!({
                            "type": "object",
                            "properties": { "idx": { "type": "integer" } }
                        }),
                    },
                    ToolDef {
                        name: "mut_tool",
                        description: "",
                        parameters: serde_json::json!({
                            "type": "object",
                            "properties": { "idx": { "type": "integer" } }
                        }),
                    },
                ]
            }

            fn tool_concurrency(&self, tool: &str, _args: &serde_json::Value) -> ToolConcurrency {
                if tool == "ro_tool" {
                    ToolConcurrency::ReadOnly
                } else {
                    ToolConcurrency::Mutating
                }
            }

            async fn run_tool_with_pictures(
                &self,
                _ctx: &BotCtx,
                _asker: &Asker,
                name: &str,
                args: &serde_json::Value,
            ) -> crate::core::Result<ToolReply> {
                let idx = args["idx"].as_u64().unwrap_or(0);
                let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(cur, Ordering::SeqCst);
                self.log.lock().unwrap().push(format!("start:{idx}"));
                let sleep_ms = if name == "ro_tool" {
                    (10 - idx) * 5
                } else {
                    10
                };
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                self.log.lock().unwrap().push(format!("end:{idx}"));
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolReply {
                    text: format!("out:{idx}"),
                    images: Vec::new(),
                    files: vec![ReplyFile {
                        name: format!("file-{idx}.txt"),
                        data: vec![idx as u8],
                        note: format!("note-{idx}"),
                    }],
                    opened: Vec::new(),
                })
            }
        }

        struct BatchProvider {
            inputs: Mutex<Vec<Input>>,
            responses: Mutex<VecDeque<Vec<ChatEvent>>>,
        }

        #[async_trait::async_trait]
        impl ChatProvider for BatchProvider {
            fn name(&self) -> &'static str {
                "batch"
            }

            fn model(&self) -> &str {
                "m1"
            }

            async fn stream(
                &self,
                request: ChatRequest,
            ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
                self.inputs.lock().unwrap().push(request.input);
                let next = self.responses.lock().unwrap().pop_front().unwrap();
                let (tx, rx) = mpsc::channel(next.len().max(1));
                tokio::spawn(async move {
                    for ev in next {
                        let _ = tx.send(Ok(ev)).await;
                    }
                });
                Ok(rx)
            }

            async fn download_file(&self, _file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
                Ok(Vec::new())
            }
        }

        let spy = Arc::new(SpyBatchFeature {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
        });
        let features: Arc<Vec<Arc<dyn Feature>>> = Arc::new(vec![spy.clone()]);
        let db = Db::open_in_memory().await.unwrap();
        let (events, _) = broadcast::channel(8);
        let ctx = BotCtx {
            http: Arc::new(Http::new("Bot test".into())),
            cache: Arc::new(
                DefaultInMemoryCache::builder()
                    .resource_types(ResourceType::empty())
                    .build(),
            ),
            gateway: Arc::new(Gateway::new(Vec::new())),
            application_id: ApplicationId::new(1),
            commands: Arc::new(Vec::new()),
            db,
            config: Arc::new(Config::parse("").unwrap()),
            ai: Ai::default(),
            web: reqwest::Client::new(),
            events,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            timers: Timers::default(),
            features,
            bot_id: UserId::new(99),
            bot_name: "VivyTest".into(),
            app_owners: Arc::new(vec![UserId::new(1)]),
            started_at: chrono::Utc::now(),
        };

        let mut calls: Vec<ToolCall> = (0..7)
            .map(|i| ToolCall {
                id: format!("c{i}"),
                name: "ro_tool".into(),
                args: serde_json::json!({ "idx": i }),
            })
            .collect();
        calls.push(ToolCall {
            id: "c7".into(),
            name: "mut_tool".into(),
            args: serde_json::json!({ "idx": 7 }),
        });
        calls.push(ToolCall {
            id: "c8".into(),
            name: "ro_tool".into(),
            args: serde_json::json!({ "idx": 8 }),
        });
        let provider = BatchProvider {
            inputs: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from([
                vec![ChatEvent::Done(Done {
                    tool_calls: calls,
                    ..Done::default()
                })],
                vec![
                    ChatEvent::TextDelta("All done".into()),
                    ChatEvent::Done(Done::default()),
                ],
            ])),
        };
        let asker = Asker {
            user: UserId::new(1),
            guild: None,
            channel: ChannelId::new(10),
            message: MessageId::new(20),
            posted: Default::default(),
        };
        let mut screen = Screen {
            reply: LiveReply::new(asker.channel, Some(asker.message)),
            preamble: Vec::new(),
            text: String::new(),
            note: None,
            unanswered: Vec::new(),
            status: None,
            shown: Vec::new(),
            message_ids: Arc::new(Mutex::new(Vec::new())),
            emoji: HashMap::new(),
            tool_files: Vec::new(),
        };
        let initial_input = Input::Full(vec![crate::ai::Turn {
            role: Role::User,
            parts: vec![Part::Text("go".into())],
        }]);
        let cancel = CancellationToken::new();
        let (_done, rounds, _files) = stream_answer(
            &ctx,
            &provider,
            &asker,
            initial_input,
            None,
            &cancel,
            &mut screen,
        )
        .await
        .unwrap()
        .unwrap();

        let max_seen = spy.max_active.load(Ordering::SeqCst);
        assert!(
            (2..=MAX_CONCURRENT_READONLY_TOOLS).contains(&max_seen),
            "expected parallel ReadOnly batch capped at 6, got {max_seen}"
        );
        let log = spy.log.lock().unwrap();
        let mut_start = log.iter().position(|e| e == "start:7").unwrap();
        let mut_end = log.iter().position(|e| e == "end:7").unwrap();
        for i in 0..7 {
            let end_pos = log.iter().position(|e| e == &format!("end:{i}")).unwrap();
            assert!(
                end_pos < mut_start,
                "ro_tool {i} ended after mut_tool 7 started"
            );
        }
        assert!(mut_end < log.iter().position(|e| e == "start:8").unwrap());

        let expected_outputs: Vec<String> = (0..9).map(|i| format!("out:{i}")).collect();
        let actual_outputs: Vec<String> =
            rounds[0].results.iter().map(|r| r.output.clone()).collect();
        assert_eq!(actual_outputs, expected_outputs);
        let actual_files: Vec<String> = screen.tool_files.iter().map(|f| f.name.clone()).collect();
        let expected_files: Vec<String> = (0..9).map(|i| format!("file-{i}.txt")).collect();
        assert_eq!(actual_files, expected_files);
    }

    #[test]
    fn format_batch_tool_status_formats_ranges_and_elapsed() {
        assert_eq!(
            format_batch_tool_status("🔍 Searching messages…", 0, 1, 3, None),
            "(1/3) 🔍 Searching messages…"
        );
        assert_eq!(
            format_batch_tool_status("🔍 Searching messages…", 0, 3, 3, None),
            "🔍 Searching messages (+2 more)…"
        );
        assert_eq!(
            format_batch_tool_status(
                "🔍 Searching messages…",
                2,
                3,
                6,
                Some(Duration::from_secs(10))
            ),
            "(3–5/6) 🔍 Searching messages (+2 more)… · 10s (❌ to stop)"
        );
    }
}
