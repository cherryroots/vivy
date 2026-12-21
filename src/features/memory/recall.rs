//! Hybrid semantic & FTS5 memory recall (`recall_memory` tool).
//!
//! Combines SQLite FTS5 BM25 keyword search (`memory_fts`) with Gemini vector embeddings
//! (`memory_embeddings`) using Reciprocal Rank Fusion (RRF, `k = 60`). Every search is
//! strictly scoped to the caller's folder (`server:<guild>` or `dm:<user>`), and gracefully
//! falls back to FTS5-only when `semantic_recall` is disabled, `GEMINI_API_KEY` is missing,
//! or the embedding API is temporarily unreachable.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};

use chrono::Utc;
use rusqlite::TransactionBehavior;
use serde::Deserialize;
use serde_json::{Value, json};
use text_splitter::{ChunkConfig, MarkdownSplitter};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use super::store::{self, NewEmbedding, PrechunkedFile, StoredEmbedding};
use crate::ai::ToolDef;
use crate::ai::gemini::embed::{self, TaskType};
use crate::core::{Asker, BotCtx, Result, user_error};
use crate::util::discord::GuildId;
use crate::util::shorten;

/// Tool name exposed to chat models.
pub const NAME: &str = "recall_memory";

/// Target maximum characters per markdown chunk.
pub const TARGET_CHUNK_CHARS: usize = 600;
/// Default number of results returned by `recall_memory`.
const DEFAULT_LIMIT: usize = 6;
/// Hard ceiling on results returned by `recall_memory`.
const MAX_LIMIT: usize = 15;
/// Candidates fetched from each retriever before RRF fusion.
const CANDIDATE_POOL: usize = 30;
/// Reciprocal Rank Fusion constant (`score = sum(1 / (k + rank))`).
const RRF_K: f64 = 60.0;
/// Minimum cosine similarity for a semantic hit to enter RRF fusion.
pub const MIN_SEMANTIC_SIMILARITY: f32 = 0.25;
/// Maximum FTS5 query tokens extracted from a user/model query.
const MAX_FTS_TOKENS: usize = 16;
/// Maximum characters per extracted FTS5 token.
const MAX_FTS_TOKEN_CHARS: usize = 64;
/// Maximum characters accepted for a `recall_memory` query (bounds Gemini embed input).
pub const MAX_QUERY_CHARS: usize = 500;
/// Maximum unindexed/stale files lazily embedded during a single `recall_memory` call.
const MAX_LAZY_FILES_PER_RECALL: usize = 8;
/// Maximum stale files backfilled per hourly upkeep tick across all scopes.
const MAX_UPKEEP_FILES_PER_TICK: usize = 24;
/// Maximum snippet characters displayed per recall hit.
const MAX_SNIPPET_CHARS: usize = 600;

/// `[features.memory]` settings for hybrid recall.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    /// Whether `recall_memory` also searches semantic embeddings when `GEMINI_API_KEY` is set.
    pub semantic_recall: bool,
    /// Gemini embedding model name (e.g. `"gemini-embedding-001"`).
    pub embed_model: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            semantic_recall: true,
            embed_model: embed::DEFAULT_MODEL.to_string(),
        }
    }
}

/// Tool definition for `recall_memory`. Kept concise (~65 tokens) to keep the prompt cache small.
pub fn def() -> ToolDef {
    ToolDef {
        name: NAME,
        description: "Search your /memories notes in this server (or DM) by meaning and keywords. \
Use when recalling facts, people, in-jokes, or past topics without opening files one by one. \
Returns matching /memories/... paths and excerpts; open full files with memory view if needed.",
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "What to search your memories for (topic, person, phrase, or question)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results to return (default 6, max 15)."
                }
            },
            "required": ["query"]
        }),
    }
}

#[derive(Debug, Deserialize)]
struct Args {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

/// One chunk extracted from a markdown memory note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub idx: usize,
    pub text: String,
    pub hash: String,
}

/// Deterministic 128-bit FNV-1a content hash (`<hex>-<len>`), matching `ai::claude::ContentKey`.
pub fn content_hash(text: &str) -> String {
    const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let bytes = text.as_bytes();
    let mut hash = OFFSET;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}-{}", bytes.len())
}

/// Parses an ATX markdown heading line (`# Title` .. `###### Title`), returning `(level, trimmed)`.
fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    if rest.trim().is_empty() {
        return None;
    }
    Some((hashes, trimmed))
}

/// Whether `line` opens or closes a fenced code block (3+ backticks or tildes).
fn is_fence_toggle(line: &str) -> Option<u8> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("```") {
        Some(b'`')
    } else if trimmed.starts_with("~~~") {
        Some(b'~')
    } else {
        None
    }
}

/// Advances `(stack, in_fence)` across a slice of complete lines, ignoring headings inside
/// fenced code blocks.
fn advance_heading_tracker(
    slice: &str,
    stack: &mut Vec<(usize, String)>,
    in_fence: &mut Option<u8>,
) {
    for line in slice.lines() {
        if let Some(fence) = is_fence_toggle(line) {
            match *in_fence {
                Some(open) if open == fence => *in_fence = None,
                None => *in_fence = Some(fence),
                _ => {}
            }
            continue;
        }
        if in_fence.is_some() {
            continue;
        }
        if let Some((level, heading)) = parse_heading(line) {
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            stack.push((level, heading.to_string()));
        }
    }
}

/// Reference helper retained for tests verifying single-pass equivalence.
#[cfg(test)]
fn headings_before(content: &str, byte_offset: usize) -> Vec<(usize, String)> {
    let mut stack = Vec::new();
    let mut in_fence = None;
    advance_heading_tracker(&content[..byte_offset], &mut stack, &mut in_fence);
    stack
}

fn piece_heading_info(piece: &str, mut in_fence: Option<u8>) -> (bool, Option<usize>) {
    let mut saw_heading = false;
    let mut all_headings = true;
    let mut first_level = None;
    let mut saw_nonempty = false;
    for line in piece.lines() {
        if let Some(fence) = is_fence_toggle(line) {
            match in_fence {
                Some(open) if open == fence => in_fence = None,
                None => in_fence = Some(fence),
                _ => {}
            }
            all_headings = false;
            saw_nonempty = true;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        let first_line = !saw_nonempty;
        saw_nonempty = true;
        if in_fence.is_some() {
            all_headings = false;
            continue;
        }
        if let Some((level, _)) = parse_heading(line) {
            if first_line {
                first_level = Some(level);
            }
            saw_heading = true;
        } else {
            all_headings = false;
        }
    }
    (saw_heading && all_headings, first_level)
}

/// Splits a markdown memory note into chunks of roughly [`TARGET_CHUNK_CHARS`] characters in
/// a single O(N) pass using [`MarkdownSplitter`], preserving active parent markdown headings
/// on continuation chunks and coalescing standalone heading-only chunks into their following
/// content chunks.
pub fn chunk_markdown(content: &str) -> Vec<Chunk> {
    let trimmed_all = content.trim();
    if trimmed_all.is_empty() {
        return Vec::new();
    }
    let splitter = MarkdownSplitter::new(ChunkConfig::new(TARGET_CHUNK_CHARS));
    let raw_pieces: Vec<(usize, &str)> = splitter
        .chunk_indices(content)
        .filter_map(|(offset, raw)| {
            let piece = raw.trim();
            (!piece.is_empty()).then_some((offset, piece))
        })
        .collect();

    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut in_fence: Option<u8> = None;
    let mut scanned_to = 0usize;

    let mut chunks = Vec::new();
    for (i, &(offset, piece)) in raw_pieces.iter().enumerate() {
        // Advance persistent tracker over newly covered complete `\n`-terminated lines once.
        if offset > scanned_to
            && let Some(rel_nl) = content[scanned_to..offset].rfind('\n')
        {
            let safe_end = scanned_to + rel_nl + 1;
            advance_heading_tracker(&content[scanned_to..safe_end], &mut stack, &mut in_fence);
            scanned_to = safe_end;
        }

        let mut active_scratch;
        let (active, fence_at_start): (&[(usize, String)], Option<u8>) = if scanned_to < offset {
            active_scratch = stack.clone();
            let mut fence_scratch = in_fence;
            advance_heading_tracker(
                &content[scanned_to..offset],
                &mut active_scratch,
                &mut fence_scratch,
            );
            (&active_scratch, fence_scratch)
        } else {
            (&stack, in_fence)
        };

        let (heading_only, first_heading_level) = piece_heading_info(piece, fence_at_start);

        // If a chunk consists solely of heading lines (outside code fences) and the next chunk
        // sits underneath it, skip emitting a redundant heading-only chunk: the next chunk
        // inherits those headings.
        if heading_only
            && let Some((_, next_piece)) = raw_pieces.get(i + 1)
            && let Some((last_level, _)) = piece.lines().rev().find_map(parse_heading)
        {
            let (_, next_first_level) = piece_heading_info(next_piece, None);
            if next_first_level.is_none_or(|nl| nl > last_level) {
                continue;
            }
        }

        let context: Vec<&str> = active
            .iter()
            .filter(|(level, heading)| {
                let under_parent = first_heading_level.is_none_or(|fl| *level < fl);
                under_parent && !piece.starts_with(heading.as_str())
            })
            .map(|(_, heading)| heading.as_str())
            .collect();

        let text = if context.is_empty() {
            piece.to_string()
        } else {
            format!("{}\n{piece}", context.join("\n"))
        };
        let hash = content_hash(&text);
        let idx = chunks.len();
        chunks.push(Chunk { idx, text, hash });
    }
    chunks
}

/// Normalizes and caps a `recall_memory` query to [`MAX_QUERY_CHARS`], returning `None` if empty.
pub fn normalize_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped: String = trimmed.chars().take(MAX_QUERY_CHARS).collect();
    let final_q = capped.trim();
    (!final_q.is_empty()).then(|| final_q.to_string())
}

/// Extracts clean Unicode alphanumeric tokens from `query`, each capped at [`MAX_FTS_TOKEN_CHARS`],
/// deduplicated case-insensitively, and capped at [`MAX_FTS_TOKENS`].
fn extract_query_tokens(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for token in query.split(|c: char| !c.is_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        let capped: String = token.chars().take(MAX_FTS_TOKEN_CHARS).collect();
        let key = capped.to_lowercase();
        if seen.insert(key) {
            tokens.push(capped);
            if tokens.len() >= MAX_FTS_TOKENS {
                break;
            }
        }
    }
    tokens
}

/// Builds a safe SQLite FTS5 `MATCH` expression from an arbitrary query string.
///
/// Strips all punctuation, emoji, and FTS5 operators (`"`, `*`, `^`, `:`, `(`, `)`, `-`, etc.),
/// and wraps every token in quotes so reserved words (`AND`, `OR`, `NOT`, `NEAR`) are matched
/// as literal words and never cause FTS5 syntax errors. Returns `None` when the query contains
/// no alphanumeric tokens.
pub fn build_fts_query(query: &str) -> Option<String> {
    let tokens = extract_query_tokens(query);
    if tokens.is_empty() {
        return None;
    }
    if tokens.len() == 1 {
        return Some(format!("\"{}\"", tokens[0]));
    }
    let individual = tokens
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    if tokens.len() <= 6 {
        let phrase = tokens.join(" ");
        Some(format!("\"{phrase}\" OR {individual}"))
    } else {
        Some(individual)
    }
}

/// Picks the chunk of `content` that overlaps most with `query` tokens (defaulting to chunk 0),
/// so FTS5 file hits align cleanly with `(path, chunk_idx)` during RRF deduplication.
fn best_chunk_for_query(content: &str, query: &str) -> (usize, String) {
    let chunks = chunk_markdown(content);
    if chunks.is_empty() {
        return (0, shorten(content.trim(), MAX_SNIPPET_CHARS));
    }
    if chunks.len() == 1 {
        return (chunks[0].idx, chunks[0].text.clone());
    }
    let query_tokens: Vec<String> = extract_query_tokens(query)
        .into_iter()
        .map(|t| t.to_lowercase())
        .collect();
    if query_tokens.is_empty() {
        return (chunks[0].idx, chunks[0].text.clone());
    }
    let mut best = &chunks[0];
    let mut best_hits = 0usize;
    for chunk in &chunks {
        let lower = chunk.text.to_lowercase();
        let hits = query_tokens
            .iter()
            .filter(|tok| lower.contains(tok.as_str()))
            .count();
        if hits > best_hits {
            best_hits = hits;
            best = chunk;
        }
    }
    (best.idx, best.text.clone())
}

/// A single retrieval hit before RRF fusion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub chunk_idx: usize,
    pub snippet: String,
}

/// Which retriever(s) matched a fused hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchSource {
    Both,
    Keyword,
    Semantic,
}

impl MatchSource {
    pub fn label(self) -> &'static str {
        match self {
            MatchSource::Both => "semantic+keyword",
            MatchSource::Keyword => "keyword",
            MatchSource::Semantic => "semantic",
        }
    }
}

/// A deduplicated, RRF-scored hybrid search result.
#[derive(Debug, Clone, PartialEq)]
pub struct FusedHit {
    pub path: String,
    pub chunk_idx: usize,
    pub snippet: String,
    pub source: MatchSource,
    pub score: f64,
}

/// Scores cached embeddings in one scope against `query_vec` by cosine similarity, returning
/// up to `limit` hits above [`MIN_SEMANTIC_SIMILARITY`] ordered highest similarity first.
pub fn score_semantic(query_vec: &[f32], embeddings: &[StoredEmbedding], limit: usize) -> Vec<Hit> {
    if query_vec.is_empty() || embeddings.is_empty() || limit == 0 {
        return Vec::new();
    }
    let query_norm = query_vec.iter().map(|&x| x * x).sum::<f32>().sqrt();
    if query_norm == 0.0 {
        return Vec::new();
    }
    let mut scored: Vec<(f32, &StoredEmbedding)> = embeddings
        .iter()
        .filter_map(|emb| {
            let sim = embed::cosine_similarity_bytes(&emb.vector, query_vec, query_norm);
            (sim >= MIN_SEMANTIC_SIMILARITY).then_some((sim, emb))
        })
        .collect();
    scored.sort_by(|(sa, ea), (sb, eb)| {
        sb.total_cmp(sa)
            .then_with(|| ea.path.cmp(&eb.path))
            .then_with(|| ea.chunk_idx.cmp(&eb.chunk_idx))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, emb)| Hit {
            path: emb.path.clone(),
            chunk_idx: emb.chunk_idx,
            snippet: emb.chunk_text.clone(),
        })
        .collect()
}

/// Fuses FTS5 keyword ranks and semantic ranks using Reciprocal Rank Fusion (`k = 60`),
/// deduplicating by `(path, chunk_idx)` and keeping the top `limit` results.
pub fn rrf_fuse(fts_hits: &[Hit], semantic_hits: &[Hit], limit: usize) -> Vec<FusedHit> {
    if limit == 0 {
        return Vec::new();
    }
    struct Acc {
        snippet: String,
        score: f64,
        has_keyword: bool,
        has_semantic: bool,
    }
    let mut by_key: HashMap<(String, usize), Acc> = HashMap::new();

    for (idx, hit) in fts_hits.iter().enumerate() {
        let contrib = 1.0 / (RRF_K + (idx + 1) as f64);
        let key = (hit.path.clone(), hit.chunk_idx);
        by_key
            .entry(key)
            .and_modify(|acc| {
                acc.score += contrib;
                acc.has_keyword = true;
            })
            .or_insert_with(|| Acc {
                snippet: hit.snippet.clone(),
                score: contrib,
                has_keyword: true,
                has_semantic: false,
            });
    }

    for (idx, hit) in semantic_hits.iter().enumerate() {
        let contrib = 1.0 / (RRF_K + (idx + 1) as f64);
        let key = (hit.path.clone(), hit.chunk_idx);
        by_key
            .entry(key)
            .and_modify(|acc| {
                acc.score += contrib;
                acc.has_semantic = true;
            })
            .or_insert_with(|| Acc {
                snippet: hit.snippet.clone(),
                score: contrib,
                has_keyword: false,
                has_semantic: true,
            });
    }

    let mut fused: Vec<FusedHit> = by_key
        .into_iter()
        .map(|((path, chunk_idx), acc)| FusedHit {
            path,
            chunk_idx,
            snippet: acc.snippet,
            source: match (acc.has_keyword, acc.has_semantic) {
                (true, true) => MatchSource::Both,
                (true, false) => MatchSource::Keyword,
                (false, true) => MatchSource::Semantic,
                (false, false) => unreachable!(),
            },
            score: acc.score,
        })
        .collect();

    fused.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.chunk_idx.cmp(&b.chunk_idx))
    });
    fused.truncate(limit);
    fused
}

/// Prechunked file metadata computed outside the SQLite write lock.
#[derive(Debug)]
struct PlannedFile {
    path: String,
    expected_content: String,
    chunk_hashes: Vec<(usize, String)>,
}

/// Chunks that need to be embedded for a set of files, skipping any chunk whose hash already
/// matches what is stored in `memory_embeddings`.
#[derive(Debug, Default)]
struct IndexPlan {
    /// Per-file prechunked metadata for every file included in this batch.
    planned_files: Vec<PlannedFile>,
    /// `(path, chunk)` pairs that are missing or stale and need an embedding call.
    to_embed: Vec<(String, Chunk)>,
    /// `true` if `max_files` stopped planning early while more files remained to check.
    hit_limit: bool,
}

/// Computes which chunks across `files` still need embedding given `existing_hashes`
/// (`(path, chunk_idx) -> content_hash`), stopping once `max_files` files with work have been
/// collected.
fn plan_chunk_indexing(
    files: &[(String, String)],
    existing_hashes: &HashMap<(String, usize), String>,
    max_files: usize,
) -> IndexPlan {
    let mut plan = IndexPlan::default();
    if max_files == 0 {
        return plan;
    }
    let mut planned_files = 0usize;
    for (path, content) in files {
        if planned_files >= max_files {
            plan.hit_limit = true;
            break;
        }
        let chunks = chunk_markdown(content);
        let stale: Vec<Chunk> = chunks
            .iter()
            .filter(|chunk| {
                existing_hashes
                    .get(&(path.clone(), chunk.idx))
                    .is_none_or(|cached| cached != &chunk.hash)
            })
            .cloned()
            .collect();
        if stale.is_empty() {
            continue;
        }
        planned_files += 1;
        plan.planned_files.push(PlannedFile {
            path: path.clone(),
            expected_content: content.clone(),
            chunk_hashes: chunks.iter().map(|c| (c.idx, c.hash.clone())).collect(),
        });
        for chunk in stale {
            plan.to_embed.push((path.clone(), chunk));
        }
    }
    plan
}

/// Returns a per-scope async mutex so concurrent `recall_memory` / `refresh_paths_bg` /
/// `backfill_upkeep` calls serialize per scope and never duplicate `:batchEmbedContents` spend.
/// Dead entries are pruned automatically via `Weak`.
fn scope_index_lock(scope: &str) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, Weak<AsyncMutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.retain(|_, w| w.strong_count() > 0);
    if let Some(existing) = map.get(scope).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(AsyncMutex::new(()));
    map.insert(scope.to_string(), Arc::downgrade(&lock));
    lock
}

/// Indexes up to `max_files` stale/unindexed files in `scope` (optionally limited to
/// `only_paths`), skipping unchanged chunk hashes. Returns the number of chunks saved.
async fn index_scope_files(
    ctx: &BotCtx,
    scope: &str,
    model: &str,
    only_paths: Option<&[String]>,
    max_files: usize,
) -> anyhow::Result<usize> {
    if !embed::has_api_key() || max_files == 0 {
        return Ok(0);
    }
    let scope_lock = scope_index_lock(scope);
    let _guard = scope_lock.lock().await;
    let (saved, hit_limit) =
        index_scope_files_locked(ctx, scope, model, only_paths, max_files).await?;
    if hit_limit {
        store::mark_scope_dirty(scope);
    }
    Ok(saved)
}

/// Inner worker for [`index_scope_files`]. Caller must hold `scope_index_lock(scope)`.
/// Returns `(saved_chunks, hit_limit)`.
async fn index_scope_files_locked(
    ctx: &BotCtx,
    scope: &str,
    model: &str,
    only_paths: Option<&[String]>,
    max_files: usize,
) -> anyhow::Result<(usize, bool)> {
    if !embed::has_api_key() || max_files == 0 || ctx.shutdown.is_cancelled() {
        return Ok((0, false));
    }

    let owned_scope = scope.to_string();
    let owned_model = model.to_string();
    let paths_filter: Option<Vec<String>> = only_paths.map(|ps| ps.to_vec());

    let (files, existing_hashes) = ctx
        .db
        .read(move |conn| {
            let folder = match paths_filter.as_deref() {
                Some(paths) => store::load_paths(conn, &owned_scope, paths)?,
                None => store::load(conn, &owned_scope)?,
            };
            let mut files: Vec<(String, String)> = folder.into_iter().collect();
            files.sort_by(|a, b| a.0.cmp(&b.0));
            let hashes = store::embedding_hashes_in_scope(conn, &owned_scope, &owned_model)?
                .into_iter()
                .map(|(p, idx, h)| ((p, idx), h))
                .collect::<HashMap<_, _>>();
            Ok((files, hashes))
        })
        .await?;

    let plan = tokio::task::spawn_blocking(move || {
        plan_chunk_indexing(&files, &existing_hashes, max_files)
    })
    .await?;
    if plan.to_embed.is_empty() {
        return Ok((0, plan.hit_limit));
    }

    let texts: Vec<&str> = plan.to_embed.iter().map(|(_, c)| c.text.as_str()).collect();
    let Some(vectors) = embed::embed_batch(
        &ctx.web,
        model,
        &texts,
        TaskType::RetrievalDocument,
        Some(embed::DEFAULT_DIMS),
    )
    .await?
    else {
        return Ok((0, true));
    };

    let packed: Vec<(String, Chunk, usize, Vec<u8>)> = plan
        .to_embed
        .into_iter()
        .zip(vectors)
        .map(|((path, chunk), vec)| {
            let dims = vec.len();
            let blob = embed::pack_vector(&vec);
            (path, chunk, dims, blob)
        })
        .collect();
    let planned_files = plan.planned_files;
    let save_scope = scope.to_string();
    let save_model = model.to_string();
    let now = Utc::now().timestamp();

    let saved = ctx
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let prechunked: Vec<PrechunkedFile<'_>> = planned_files
                .iter()
                .map(|pf| PrechunkedFile {
                    path: pf.path.as_str(),
                    expected_content: pf.expected_content.as_str(),
                    chunk_hashes: pf.chunk_hashes.clone(),
                })
                .collect();
            let row_refs: Vec<NewEmbedding<'_>> = packed
                .iter()
                .map(|(path, chunk, dims, blob)| NewEmbedding {
                    path: path.as_str(),
                    chunk_idx: chunk.idx,
                    chunk_text: chunk.text.as_str(),
                    content_hash: chunk.hash.as_str(),
                    dims: *dims,
                    vector: blob.as_slice(),
                })
                .collect();
            let saved = store::save_embeddings_prechunked(
                &tx,
                &save_scope,
                &save_model,
                &prechunked,
                &row_refs,
                now,
            )?;
            tx.commit()?;
            Ok(saved)
        })
        .await?;

    Ok((saved, plan.hit_limit))
}

/// Spawns a non-blocking background task to refresh embeddings for recently changed paths,
/// without slowing down `memory` writes. No-op when semantic recall is disabled or no
/// `GEMINI_API_KEY` is configured.
pub fn refresh_paths_bg(ctx: &BotCtx, scope: String, paths: Vec<String>) {
    if paths.is_empty() || !embed::has_api_key() {
        return;
    }
    let settings: Settings = ctx.config.feature_part("memory").unwrap_or_default();
    if !settings.semantic_recall {
        return;
    }
    let ctx = ctx.clone();
    let model = settings.embed_model;
    ctx.tasks.clone().spawn(async move {
        if ctx.shutdown.is_cancelled() {
            return;
        }
        match index_scope_files(&ctx, &scope, &model, Some(&paths), paths.len()).await {
            Ok(n) if n > 0 => debug!(scope, chunks = n, "refreshed memory embeddings"),
            Ok(_) => {}
            Err(err) => warn!(scope, "background memory embedding refresh failed: {err:#}"),
        }
    });
}

/// Backfills missing/stale memory embeddings during the hourly memory upkeep loop, capped
/// gently per tick so startup and large folders stay smooth.
pub async fn backfill_upkeep(ctx: &BotCtx) -> Result<()> {
    let settings: Settings = ctx.config.feature_part("memory").unwrap_or_default();
    if !settings.semantic_recall || !embed::has_api_key() {
        return Ok(());
    }
    let scopes = ctx.db.read(|conn| Ok(store::all_scopes(conn)?)).await?;
    let mut remaining_files = MAX_UPKEEP_FILES_PER_TICK;
    let mut total_chunks = 0usize;

    for scope in scopes {
        if remaining_files == 0 || ctx.shutdown.is_cancelled() {
            break;
        }
        if let Some(guild) = scope
            .strip_prefix("server:")
            .and_then(|id| id.parse::<u64>().ok())
            && !ctx.gate("memory").allows_guild(GuildId::new(guild))
        {
            continue;
        }
        let budget = remaining_files.min(MAX_LAZY_FILES_PER_RECALL);
        match index_scope_files(ctx, &scope, &settings.embed_model, None, budget).await {
            Ok(embedded) => {
                if embedded > 0 {
                    total_chunks += embedded;
                    remaining_files = remaining_files.saturating_sub(budget);
                }
            }
            Err(err) => {
                warn!(scope, "upkeep memory embedding backfill failed: {err:#}");
                // Stop this tick on API failure (e.g. quota/outage) rather than hammering.
                break;
            }
        }
    }
    if total_chunks > 0 {
        info!(chunks = total_chunks, "backfilled memory embeddings");
    }
    Ok(())
}

/// Formats fused recall hits concisely for the model.
pub fn format_results(hits: &[FusedHit]) -> String {
    if hits.is_empty() {
        return "No matching memories found.".to_string();
    }
    let mut out = format!(
        "Found {} matching {}:\n",
        hits.len(),
        if hits.len() == 1 {
            "memory"
        } else {
            "memories"
        }
    );
    for (idx, hit) in hits.iter().enumerate() {
        let snippet = shorten(hit.snippet.trim(), MAX_SNIPPET_CHARS);
        out.push_str(&format!(
            "\n{}. {} [{}]\n{}\n",
            idx + 1,
            hit.path,
            hit.source.label(),
            snippet
        ));
    }
    out.trim_end().to_string()
}

/// Runs the `recall_memory` tool for `asker`, strictly isolated to their server or DM scope.
pub async fn run(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let args: Args = serde_json::from_value(args.clone())
        .map_err(|err| user_error(format!("not valid recall_memory arguments: {err}")))?;
    let Some(query) = normalize_query(&args.query) else {
        return Err(user_error("query cannot be empty"));
    };
    let query = query.as_str();
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let scope = store::scope(asker.guild.map(|g| g.get()), asker.user.get());
    let settings: Settings = ctx.config.feature_part("memory").unwrap_or_default();

    let run_semantic = settings.semantic_recall && embed::has_api_key();
    let fts_query = build_fts_query(query);
    let fts_scope = scope.clone();
    let fts_fut = async move {
        let Some(fts_query) = fts_query else {
            return Ok(Vec::new());
        };
        let rows = ctx
            .db
            .read(move |conn| {
                Ok(store::search_fts(
                    conn,
                    &fts_scope,
                    &fts_query,
                    CANDIDATE_POOL,
                )?)
            })
            .await?;
        let hits: Vec<Hit> = rows
            .into_iter()
            .map(|(path, content)| {
                let (chunk_idx, snippet) = best_chunk_for_query(&content, query);
                Hit {
                    path,
                    chunk_idx,
                    snippet,
                }
            })
            .collect();
        Ok::<_, anyhow::Error>(hits)
    };

    let embed_fut = async {
        if !run_semantic {
            return None;
        }
        match embed::embed_text(
            &ctx.web,
            &settings.embed_model,
            query,
            TaskType::RetrievalQuery,
            Some(embed::DEFAULT_DIMS),
        )
        .await
        {
            Ok(vec) => vec,
            Err(err) => {
                warn!(
                    scope,
                    "query embedding failed, falling back to FTS5: {err:#}"
                );
                None
            }
        }
    };

    let sem_scope = scope.clone();
    let sem_model = settings.embed_model.clone();
    let cached_fut = async move {
        if !run_semantic {
            return Result::Ok(Vec::new());
        }
        let scope_lock = scope_index_lock(&sem_scope);
        let _guard = scope_lock.lock().await;
        let (dirty, dirty_gen) = store::scope_dirty_gen(&sem_scope);
        if dirty {
            match index_scope_files_locked(
                ctx,
                &sem_scope,
                &sem_model,
                None,
                MAX_LAZY_FILES_PER_RECALL,
            )
            .await
            {
                Ok((_, hit_limit)) => {
                    if !hit_limit {
                        store::mark_scope_clean_if_gen(&sem_scope, dirty_gen);
                    }
                }
                Err(err) => {
                    warn!(
                        scope = sem_scope,
                        "lazy memory embedding failed, using existing cache: {err:#}"
                    );
                }
            }
        }
        let read_scope = sem_scope.clone();
        let read_model = sem_model.clone();
        let cached = ctx
            .db
            .read(move |conn| Ok(store::embeddings_in_scope(conn, &read_scope, &read_model)?))
            .await?;
        drop(_guard);
        Ok::<_, anyhow::Error>(cached)
    };

    let (fts_res, query_vec, cached_res) = tokio::join!(fts_fut, embed_fut, cached_fut);
    let fts_hits = fts_res?;
    let cached = cached_res?;

    let semantic_hits = match query_vec {
        Some(query_vec) if !cached.is_empty() => {
            tokio::task::spawn_blocking(move || score_semantic(&query_vec, &cached, CANDIDATE_POOL))
                .await
                .map_err(|err| anyhow::anyhow!("semantic scoring task failed: {err}"))?
        }
        _ => Vec::new(),
    };

    let fused = rrf_fuse(&fts_hits, &semantic_hits, limit);
    Ok(format_results(&fused))
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::features::memory::folder::Folder;

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::core::db::migrate(&mut conn, "memory", store::MIGRATIONS).unwrap();
        conn
    }

    #[test]
    fn migration_6_backfills_existing_files_and_stays_synced() {
        // Run migrations 1..=5 first, insert pre-existing notes, then apply migration 6.
        let mut conn = Connection::open_in_memory().unwrap();
        crate::core::db::migrate(&mut conn, "memory", &store::MIGRATIONS[..5]).unwrap();
        conn.execute(
            "INSERT INTO memory_files (scope, path, content, updated_at, updated_by)
             VALUES ('server:1', '/memories/users/7/games.md', 'Loves Elden Ring and Hollow Knight', 100, 7)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_files (scope, path, content, updated_at, updated_by)
             VALUES ('server:2', '/memories/users/8/games.md', 'Loves Elden Ring too', 100, 8)",
            [],
        )
        .unwrap();

        assert_eq!(
            crate::core::db::migrate(&mut conn, "memory", store::MIGRATIONS).unwrap(),
            store::MIGRATIONS.len() - 5
        );

        // Backfilled row is immediately searchable in server:1 only.
        let q = build_fts_query("elden ring").unwrap();
        let hits = store::search_fts(&conn, "server:1", &q, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "/memories/users/7/games.md");

        // Now test insert, update, and delete via store::save.
        let before = store::load(&conn, "server:1").unwrap();
        let mut after = before.clone();
        after.insert(
            "/memories/server/movies.md".into(),
            "Watched Spirited Away on Friday".into(),
        );
        after.insert(
            "/memories/users/7/games.md".into(),
            "Now playing Factorio every evening".into(),
        );
        store::save(&conn, "server:1", &before, &after, 7, 200).unwrap();

        // Updated content matches new terms and no longer matches old terms.
        let old_hits = store::search_fts(&conn, "server:1", &q, 10).unwrap();
        assert!(old_hits.is_empty());
        let new_hits =
            store::search_fts(&conn, "server:1", &build_fts_query("factorio").unwrap(), 10)
                .unwrap();
        assert_eq!(new_hits.len(), 1);
        assert_eq!(new_hits[0].0, "/memories/users/7/games.md");

        // Cache an embedding, then verify update and delete prune stale embeddings.
        let chunks = chunk_markdown(&after["/memories/server/movies.md"]);
        let vec_blob = embed::pack_vector(&[1.0, 0.0, 0.0]);
        store::save_embeddings(
            &conn,
            "server:1",
            embed::DEFAULT_MODEL,
            &[("/memories/server/movies.md", chunks.len())],
            &[NewEmbedding {
                path: "/memories/server/movies.md",
                chunk_idx: 0,
                chunk_text: &chunks[0].text,
                content_hash: &chunks[0].hash,
                dims: 3,
                vector: &vec_blob,
            }],
            200,
        )
        .unwrap();
        assert_eq!(
            store::embeddings_in_scope(&conn, "server:1", embed::DEFAULT_MODEL)
                .unwrap()
                .len(),
            1
        );

        // Changing the file content prunes the stale chunk embedding immediately.
        let mut edited = after.clone();
        edited.insert(
            "/memories/server/movies.md".into(),
            "Watched Akira instead".into(),
        );
        store::save(&conn, "server:1", &after, &edited, 7, 250).unwrap();
        assert!(
            store::embeddings_in_scope(&conn, "server:1", embed::DEFAULT_MODEL)
                .unwrap()
                .is_empty()
        );

        // Deleting the file removes it from FTS5 and embeddings.
        let mut deleted = edited.clone();
        deleted.remove("/memories/server/movies.md");
        store::save(&conn, "server:1", &edited, &deleted, 7, 300).unwrap();
        assert!(
            store::search_fts(&conn, "server:1", &build_fts_query("akira").unwrap(), 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn fts5_sanitizer_handles_special_chars_operators_and_emoji_without_error() {
        let conn = db();
        let mut folder = Folder::new();
        folder.insert(
            "/memories/server/culture.md".into(),
            "Cherry's co-op café AND coffee OR tea NOT soda: 100% cozy!".into(),
        );
        store::save(&conn, "server:1", &Folder::new(), &folder, 1, 100).unwrap();

        let tricky_queries = [
            "",
            "   ",
            "\"unclosed quote",
            "foo:bar baz* ^start (group) -exclude +plus",
            "AND OR NOT NEAR",
            "Cherry's co-op café!",
            "🦀🔥✨",
            "coffee 🦀 (NOT tea) : \"quoted\"",
            "SELECT * FROM memory_files; DROP TABLE memory_files;--",
        ];
        for raw in tricky_queries {
            if let Some(fts_q) = build_fts_query(raw) {
                let res = store::search_fts(&conn, "server:1", &fts_q, 10);
                assert!(
                    res.is_ok(),
                    "FTS5 failed for raw={raw:?} -> fts={fts_q:?}: {res:?}"
                );
            }
        }
        assert_eq!(build_fts_query(""), None);
        assert_eq!(build_fts_query("🦀🔥???---"), None);

        // Reserved boolean words are safely matched as literal terms.
        let q = build_fts_query("AND OR NOT").unwrap();
        let hits = store::search_fts(&conn, "server:1", &q, 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn recall_strictly_isolates_scopes() {
        let conn = db();
        let mut s1 = Folder::new();
        s1.insert(
            "/memories/server/secret.md".into(),
            "server one dragon".into(),
        );
        let mut s2 = Folder::new();
        s2.insert(
            "/memories/server/secret.md".into(),
            "server two dragon".into(),
        );
        let mut dm1 = Folder::new();
        dm1.insert("/memories/private.md".into(), "dm private dragon".into());

        store::save(&conn, "server:1", &Folder::new(), &s1, 1, 100).unwrap();
        store::save(&conn, "server:2", &Folder::new(), &s2, 2, 100).unwrap();
        store::save(&conn, "dm:1", &Folder::new(), &dm1, 1, 100).unwrap();

        let vec_blob = embed::pack_vector(&[1.0, 0.0, 0.0]);
        for (scope, path, text) in [
            (
                "server:1",
                "/memories/server/secret.md",
                "server one dragon",
            ),
            (
                "server:2",
                "/memories/server/secret.md",
                "server two dragon",
            ),
            ("dm:1", "/memories/private.md", "dm private dragon"),
        ] {
            store::save_embeddings(
                &conn,
                scope,
                embed::DEFAULT_MODEL,
                &[(path, 1)],
                &[NewEmbedding {
                    path,
                    chunk_idx: 0,
                    chunk_text: text,
                    content_hash: &content_hash(text),
                    dims: 3,
                    vector: &vec_blob,
                }],
                100,
            )
            .unwrap();
        }

        // FTS5 in server:1 returns ONLY server:1.
        let q = build_fts_query("dragon").unwrap();
        let fts_s1 = store::search_fts(&conn, "server:1", &q, 10).unwrap();
        assert_eq!(fts_s1.len(), 1);
        assert!(fts_s1[0].1.contains("server one"));

        // Semantic in server:1 returns ONLY server:1.
        let embs_s1 = store::embeddings_in_scope(&conn, "server:1", embed::DEFAULT_MODEL).unwrap();
        let sem_s1 = score_semantic(&[1.0, 0.0, 0.0], &embs_s1, 10);
        assert_eq!(sem_s1.len(), 1);
        assert_eq!(sem_s1[0].snippet, "server one dragon");

        // DM scope sees only DM notes.
        let embs_dm = store::embeddings_in_scope(&conn, "dm:1", embed::DEFAULT_MODEL).unwrap();
        let sem_dm = score_semantic(&[1.0, 0.0, 0.0], &embs_dm, 10);
        assert_eq!(sem_dm.len(), 1);
        assert_eq!(sem_dm[0].path, "/memories/private.md");
    }

    #[test]
    fn rrf_fusion_ranks_and_deduplicates_and_supports_fts_only_fallback() {
        let fts = vec![
            Hit {
                path: "/memories/a.md".into(),
                chunk_idx: 0,
                snippet: "alpha".into(),
            },
            Hit {
                path: "/memories/b.md".into(),
                chunk_idx: 0,
                snippet: "beta".into(),
            },
        ];
        let sem = vec![
            Hit {
                path: "/memories/c.md".into(),
                chunk_idx: 0,
                snippet: "gamma".into(),
            },
            Hit {
                path: "/memories/b.md".into(),
                chunk_idx: 0,
                snippet: "beta".into(),
            },
        ];

        // b.md appears at rank 2 in both -> 2 / 62 ~= 0.03226, beating single rank-1 hits (1 / 61 ~= 0.01639).
        let fused = rrf_fuse(&fts, &sem, 6);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].path, "/memories/b.md");
        assert_eq!(fused[0].source, MatchSource::Both);
        assert!((fused[0].score - (2.0 / 62.0)).abs() < 1e-9);
        assert_eq!(fused[1].path, "/memories/a.md");
        assert_eq!(fused[1].source, MatchSource::Keyword);
        assert_eq!(fused[2].path, "/memories/c.md");
        assert_eq!(fused[2].source, MatchSource::Semantic);

        // FTS5-only fallback when semantic hits are empty.
        let fts_only = rrf_fuse(&fts, &[], 6);
        assert_eq!(fts_only.len(), 2);
        assert!(fts_only.iter().all(|h| h.source == MatchSource::Keyword));
        assert!(format_results(&fts_only).contains("[keyword]"));
        assert_eq!(format_results(&[]), "No matching memories found.");
    }

    #[test]
    fn chunking_preserves_headings_and_skips_unchanged_hashes() {
        let p1 = "Elden Ring boss fights and Soulsborne lore are a favorite topic. ".repeat(12);
        let p2 = "Baldur's Gate 3 co-op runs happen on Saturday nights with friends. ".repeat(12);
        let doc = format!("# Gaming\n\n## RPGs\n\n{p1}\n\n{p2}");

        let chunks = chunk_markdown(&doc);
        assert!(chunks.len() >= 2, "expected long doc to split: {chunks:#?}");
        // Continuation chunks under ## RPGs keep heading context.
        for chunk in &chunks {
            assert!(
                chunk.text.contains("# Gaming") || chunk.text.contains("## RPGs"),
                "missing heading context in chunk {}: {}",
                chunk.idx,
                chunk.text
            );
        }

        // Planning indexing with all chunk hashes already cached skips every chunk.
        let mut cached: HashMap<(String, usize), String> = chunks
            .iter()
            .map(|c| (("/memories/games.md".to_string(), c.idx), c.hash.clone()))
            .collect();
        let files = vec![("/memories/games.md".to_string(), doc.clone())];
        let plan_none = plan_chunk_indexing(&files, &cached, 8);
        assert!(plan_none.to_embed.is_empty());

        // Invalidating only chunk 1 causes ONLY chunk 1 to be scheduled for re-embedding.
        cached.insert(
            ("/memories/games.md".to_string(), 1),
            "stale-hash".to_string(),
        );
        let plan_one = plan_chunk_indexing(&files, &cached, 8);
        assert_eq!(plan_one.to_embed.len(), 1);
        assert_eq!(plan_one.to_embed[0].1.idx, 1);
    }

    #[test]
    fn partial_edit_preserves_unchanged_chunks_and_prunes_modified_ones() {
        let conn = db();
        let section_a = format!(
            "# Games\n\n{}",
            "Loves playing Elden Ring and exploring every dungeon. ".repeat(7)
        );
        let section_b = format!(
            "# Music\n\n{}",
            "Listens to city pop and jazz fusion while coding late. ".repeat(7)
        );
        let original = format!("{section_a}\n\n{section_b}");
        let orig_chunks = chunk_markdown(&original);
        assert_eq!(orig_chunks.len(), 2, "expected 2 chunks: {orig_chunks:#?}");

        let mut f1 = Folder::new();
        f1.insert("/memories/users/1/notes.md".into(), original);
        store::save(&conn, "server:1", &Folder::new(), &f1, 1, 100).unwrap();

        let vec_blob = embed::pack_vector(&[1.0, 0.0, 0.0]);
        let new_rows: Vec<NewEmbedding<'_>> = orig_chunks
            .iter()
            .map(|c| NewEmbedding {
                path: "/memories/users/1/notes.md",
                chunk_idx: c.idx,
                chunk_text: &c.text,
                content_hash: &c.hash,
                dims: 3,
                vector: &vec_blob,
            })
            .collect();
        store::save_embeddings(
            &conn,
            "server:1",
            embed::DEFAULT_MODEL,
            &[("/memories/users/1/notes.md", orig_chunks.len())],
            &new_rows,
            100,
        )
        .unwrap();

        // Edit only the second section: chunk 0 stays cached, chunk 1 is pruned.
        let section_b_edited = format!(
            "# Music\n\n{}",
            "Switched to shoegaze and ambient soundtracks recently. ".repeat(7)
        );
        let updated = format!("{section_a}\n\n{section_b_edited}");
        let mut f2 = Folder::new();
        f2.insert("/memories/users/1/notes.md".into(), updated);
        store::save(&conn, "server:1", &f1, &f2, 1, 200).unwrap();

        let remaining =
            store::embedding_hashes_in_scope(&conn, "server:1", embed::DEFAULT_MODEL).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].1, 0);
        assert_eq!(remaining[0].2, orig_chunks[0].hash);
    }

    #[test]
    fn score_semantic_filters_low_similarity_and_best_chunk_aligns() {
        let embs = vec![
            StoredEmbedding {
                path: "/memories/close.md".into(),
                chunk_idx: 0,
                chunk_text: "very relevant".into(),
                vector: embed::pack_vector(&[0.95, 0.05, 0.0]),
            },
            StoredEmbedding {
                path: "/memories/unrelated.md".into(),
                chunk_idx: 0,
                chunk_text: "orthogonal".into(),
                vector: embed::pack_vector(&[0.0, 1.0, 0.0]),
            },
        ];
        let hits = score_semantic(&[1.0, 0.0, 0.0], &embs, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/memories/close.md");

        let p1 = "Cats and dogs are cute pets that sleep all day. ".repeat(15);
        let p2 = "Rust async programming with Tokio and SQLite FTS5. ".repeat(15);
        let doc = format!("# Pets\n\n{p1}\n\n# Code\n\n{p2}");
        let (idx, snippet) = best_chunk_for_query(&doc, "SQLite FTS5");
        assert!(idx >= 1);
        assert!(snippet.contains("FTS5"));
    }

    #[test]
    fn tool_definition_stays_concise() {
        let def = def();
        assert_eq!(def.name, NAME);
        // Keep description lean (~70 tokens) so prompt cache stays small.
        assert!(
            def.description.split_whitespace().count() <= 65,
            "description too wordy: {}",
            def.description
        );
    }

    #[test]
    fn save_embeddings_never_resurrects_deleted_or_edited_files_and_join_hides_orphans() {
        let conn = db();
        let mut initial = Folder::new();
        initial.insert(
            "/memories/users/1/secret.md".into(),
            "My private phone number is 555-0199".into(),
        );
        initial.insert(
            "/memories/users/1/bio.md".into(),
            "Old unredacted bio secret".into(),
        );
        store::save(&conn, "server:1", &Folder::new(), &initial, 1, 100).unwrap();

        // Simulate chunks computed before an async `embed_batch` HTTP call starts.
        let secret_chunks = chunk_markdown(&initial["/memories/users/1/secret.md"]);
        let bio_chunks = chunk_markdown(&initial["/memories/users/1/bio.md"]);
        let vec_blob = embed::pack_vector(&[1.0, 0.0, 0.0]);

        // While `embed_batch` is in flight: `/memory forget` deletes secret.md and
        // redacts bio.md.
        let mut after_forget = Folder::new();
        after_forget.insert(
            "/memories/users/1/bio.md".into(),
            "Redacted safe bio".into(),
        );
        store::save(&conn, "server:1", &initial, &after_forget, 1, 200).unwrap();

        // Now the stale `embed_batch` finishes and tries to save both files' old chunks.
        let saved = store::save_embeddings(
            &conn,
            "server:1",
            embed::DEFAULT_MODEL,
            &[
                ("/memories/users/1/secret.md", secret_chunks.len()),
                ("/memories/users/1/bio.md", bio_chunks.len()),
            ],
            &[
                NewEmbedding {
                    path: "/memories/users/1/secret.md",
                    chunk_idx: 0,
                    chunk_text: &secret_chunks[0].text,
                    content_hash: &secret_chunks[0].hash,
                    dims: 3,
                    vector: &vec_blob,
                },
                NewEmbedding {
                    path: "/memories/users/1/bio.md",
                    chunk_idx: 0,
                    chunk_text: &bio_chunks[0].text,
                    content_hash: &bio_chunks[0].hash,
                    dims: 3,
                    vector: &vec_blob,
                },
            ],
            250,
        )
        .unwrap();
        assert_eq!(saved, 0, "stale deleted/edited chunks must be skipped");
        assert!(
            store::embeddings_in_scope(&conn, "server:1", embed::DEFAULT_MODEL)
                .unwrap()
                .is_empty()
        );

        // Even if an orphaned row somehow exists directly in `memory_embeddings`,
        // `embeddings_in_scope`'s INNER JOIN with `memory_files` must never return it.
        conn.execute(
            "INSERT INTO memory_embeddings
                (scope, path, chunk_idx, chunk_text, content_hash, model, dims, vector, updated_at)
             VALUES ('server:1', '/memories/users/1/ghost.md', 0, 'forgotten secret', 'h', ?1, 3, ?2, 300)",
            rusqlite::params![embed::DEFAULT_MODEL, vec_blob],
        )
        .unwrap();
        assert!(
            store::embeddings_in_scope(&conn, "server:1", embed::DEFAULT_MODEL)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn query_and_fts_token_lengths_are_capped() {
        assert_eq!(normalize_query("   "), None);
        let huge = "a".repeat(1200);
        let norm = normalize_query(&huge).unwrap();
        assert_eq!(norm.chars().count(), MAX_QUERY_CHARS);

        let long_tok = format!("{} {}", "x".repeat(200), "y".repeat(150));
        let tokens = extract_query_tokens(&long_tok);
        assert_eq!(tokens.len(), 2);
        assert!(
            tokens
                .iter()
                .all(|t| t.chars().count() <= MAX_FTS_TOKEN_CHARS)
        );
    }

    #[test]
    fn scope_index_lock_coalesces_same_scope_and_separates_others() {
        let a1 = scope_index_lock("server:test-lock-1");
        let a2 = scope_index_lock("server:test-lock-1");
        let b1 = scope_index_lock("server:test-lock-2");
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b1));
        assert!(a1.try_lock().is_ok());
        let _held = a1.try_lock().unwrap();
        assert!(a2.try_lock().is_err());
        assert!(b1.try_lock().is_ok());
    }

    #[test]
    fn chunk_markdown_single_pass_matches_reference_headings_before() {
        let mut doc = String::from("# Top\n## Empty Parent\n### Sub Section\n");
        doc.push_str("```rust\n# Not a heading\n## Still fenced\n```\n");
        for i in 0..12 {
            doc.push_str(&format!("Paragraph {i}: {} end.\n\n", "word ".repeat(30)));
        }
        doc.push_str("~~~\n# Tilde fenced heading\n~~~\n");
        doc.push_str("## Sibling Section\n");
        for i in 0..10 {
            doc.push_str(&format!("Sibling {i}: {} done.\n\n", "alpha ".repeat(25)));
        }

        // Compare our single-pass `chunk_markdown` output against running `headings_before`
        // per piece directly.
        let splitter = MarkdownSplitter::new(ChunkConfig::new(TARGET_CHUNK_CHARS));
        let raw_pieces: Vec<(usize, &str)> = splitter
            .chunk_indices(&doc)
            .filter_map(|(offset, raw)| {
                let piece = raw.trim();
                (!piece.is_empty()).then_some((offset, piece))
            })
            .collect();
        let mut expected = Vec::new();
        for (i, &(offset, piece)) in raw_pieces.iter().enumerate() {
            let heading_only = piece
                .lines()
                .all(|line| line.trim().is_empty() || parse_heading(line).is_some());
            if heading_only
                && let Some((_, next_piece)) = raw_pieces.get(i + 1)
                && let Some((last_level, _)) = piece.lines().rev().find_map(parse_heading)
            {
                let next_first_level =
                    parse_heading(next_piece.lines().next().unwrap_or("")).map(|(l, _)| l);
                if next_first_level.is_none_or(|nl| nl > last_level) {
                    continue;
                }
            }
            let first_line = piece.lines().next().unwrap_or("");
            let first_heading_level = parse_heading(first_line).map(|(level, _)| level);
            let active = headings_before(&doc, offset);
            let context: Vec<&str> = active
                .iter()
                .filter(|(level, heading)| {
                    let under_parent = first_heading_level.is_none_or(|fl| *level < fl);
                    under_parent && !piece.starts_with(heading.as_str())
                })
                .map(|(_, heading)| heading.as_str())
                .collect();
            let text = if context.is_empty() {
                piece.to_string()
            } else {
                format!("{}\n{piece}", context.join("\n"))
            };
            let hash = content_hash(&text);
            expected.push(Chunk {
                idx: expected.len(),
                text,
                hash,
            });
        }
        assert_eq!(chunk_markdown(&doc), expected);
    }

    #[test]
    fn chunk_markdown_ignores_hash_comments_inside_fenced_code_blocks() {
        // 1. A split fenced code block whose continuation chunk begins with `# comment`
        // must keep `# Parent Heading` (and must NOT drop it as an H1 heading).
        let filler = "x = 1234567890\n".repeat(38); // > 570 chars so splitter splits code block
        let doc = format!("# Parent Heading\n\n```python\n{filler}# python comment\ny = 42\n```\n");
        let chunks = chunk_markdown(&doc);
        assert!(
            chunks.len() >= 2,
            "expected code block to split into multiple chunks: {chunks:?}"
        );
        let comment_chunk = chunks
            .iter()
            .find(|c| c.text.contains("# python comment"))
            .expect("comment chunk present");
        assert!(
            comment_chunk.text.starts_with("# Parent Heading\n"),
            "continuation fenced chunk must retain parent heading, got:\n{}",
            comment_chunk.text
        );

        // 2. A fenced chunk containing only `# comment` lines must NOT be treated as a
        // standalone heading-only chunk and discarded before the next section.
        let filler2 = "pass\n".repeat(120);
        let doc2 = format!(
            "# Code Notes\n\n```python\n{filler2}\n```\n\n```python\n# standalone fenced comment\n```\n\n# Following Heading\nbody\n"
        );
        let chunks2 = chunk_markdown(&doc2);
        assert!(
            chunks2
                .iter()
                .any(|c| c.text.contains("# standalone fenced comment")),
            "standalone fenced # comment chunk must not be skipped as heading_only: {chunks2:?}"
        );
    }

    #[tokio::test]
    async fn dirty_scope_generation_and_lock_prevent_concurrent_recall_race() {
        use tokio::sync::Notify;

        let scope = "server:recall-race-test-42";
        store::mark_scope_dirty(scope);
        let (dirty0, gen0) = store::scope_dirty_gen(scope);
        assert!(dirty0);

        let lock = scope_index_lock(scope);
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let entered_c = entered.clone();
        let release_c = release.clone();
        let lock1 = lock.clone();
        let h1 = tokio::spawn(async move {
            let _g = lock1.lock().await;
            let (d, g) = store::scope_dirty_gen(scope);
            assert!(d);
            entered_c.notify_one();
            release_c.notified().await;
            store::mark_scope_clean_if_gen(scope, g);
            g
        });

        entered.notified().await;

        // While caller 1 holds the lock, caller 2 waits cleanly (cannot prematurely skip).
        let lock2 = lock.clone();
        let h2 = tokio::spawn(async move {
            let _g = lock2.lock().await;
            store::scope_dirty_gen(scope)
        });
        tokio::task::yield_now().await;
        assert!(
            !h2.is_finished(),
            "second recall must wait behind scope_index_lock"
        );

        // Also simulate a concurrent mutation bumping generation while caller 1 is mid-index.
        store::mark_scope_dirty(scope);
        release.notify_one();
        let g1 = h1.await.unwrap();
        assert_eq!(g1, gen0);

        // Caller 2 wakes up after caller 1 drops the lock and STILL sees dirty=true because a
        // mutation bumped generation past `gen0`.
        let (dirty_after, gen_after) = h2.await.unwrap();
        assert!(dirty_after);
        assert!(gen_after > gen0);

        // When no concurrent mutation occurs, mark_scope_clean_if_gen marks clean for caller 2.
        let _g = lock.lock().await;
        store::mark_scope_clean_if_gen(scope, gen_after);
        assert!(!store::scope_dirty_gen(scope).0);
    }
}
