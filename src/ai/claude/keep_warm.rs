//! Keeps chat's prompt cache warm through quiet stretches.
//!
//! Chat answers and chime-ins cache their system prompt and tools (about 14k tokens) for
//! an hour. The hour counts from the start of the last request that read or wrote them, and
//! every read starts it over for free. After an hour with no chat, the next answer writes
//! them again at 2x the input price (about $0.11 on Opus 5.5).
//!
//! So shortly before the hour is up (`keep_cache_warm_minutes` after the last use, 58 by
//! default), a ping sends the same system prompt and tools with `max_tokens: 0`: Claude
//! reads the cache and stops, which costs only the read (about $0.003) and starts the hour
//! over. Every chat request with the same prompt and tools counts as a use, so while people
//! talk there are no pings at all. After `keep_cache_warm_hours` without chat it stops:
//! pinging longer than that costs more than writing the cache once.
//!
//! Counted per day in `claude_keep_warm`, for the status picture and the savings doc:
//! - pings, and what they cost (also in the spend, as the job "keep_warm");
//! - cold pings: a ping that had to write the cache, so it had expired already (the wait
//!   is too close to an hour);
//! - saves: a chat request more than an hour after the last chat, which found the cache
//!   warm thanks to a ping, and the write that saved.

use std::cmp::Reverse;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::params;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::collect::Usage;
use super::{Sender, messages, price, set_container};
use crate::ai::spend::{Spend, Used};
use crate::core::Timers;
use crate::core::db::Db;

pub const MIGRATIONS: &[&str] = &[
    // 1: per day (UTC, "2026-10-11"): pings and what they cost, pings that found the cache
    // cold, and cold starts the pings saved, with what those writes would have cost.
    "CREATE TABLE claude_keep_warm (
        day TEXT PRIMARY KEY,
        pings INTEGER NOT NULL DEFAULT 0,
        ping_usd REAL NOT NULL DEFAULT 0,
        cold_pings INTEGER NOT NULL DEFAULT 0,
        saves INTEGER NOT NULL DEFAULT 0,
        saved_usd REAL NOT NULL DEFAULT 0
    );",
];

/// How long Anthropic keeps the prompt cached after a use.
const CACHE_LIFETIME: TimeDelta = TimeDelta::hours(1);
/// Waits after a failed ping, doubling up to the last.
const RETRY_WAITS: [u64; 4] = [60, 120, 300, 900];
/// How long to sleep when there's nothing to keep warm, before looking again.
const IDLE_CHECK: Duration = Duration::from_secs(5 * 60);

/// Shared by the Claude provider, which reports each chat request, and the loop that
/// pings. Cheap to clone.
#[derive(Clone)]
pub struct KeepWarm {
    state: Arc<Mutex<State>>,
    sender: Sender,
    spend: Option<Spend>,
    /// Ping this long after the last use.
    after: TimeDelta,
    /// Stop pinging this long after the last chat.
    stop_after: TimeDelta,
}

/// Maximum number of warm cache prefix slots tracked simultaneously (one per active
/// guild/prompt variant).
const MAX_SLOTS: usize = 3;

/// What the cache holds and when it was used.
#[derive(Debug, Default)]
struct State {
    slots: Vec<Slot>,
}

/// One warm prompt-cache slot, keyed by [`prefix_key`].
#[derive(Debug, Clone)]
struct Slot {
    /// What a ping sends: the last chat request without its conversation.
    ping: Value,
    /// Which prompt and tools `ping` caches (see [`prefix_key`]).
    key: String,
    /// The start of the last request that used the cached prefix: chat or a ping.
    last_use: DateTime<Utc>,
    /// The start of the last chat request that used it.
    last_chat: DateTime<Utc>,
    /// The start of the last ping that worked.
    last_ping: Option<DateTime<Utc>>,
    /// The prefix's size in tokens, as the last ping reported it.
    prefix_tokens: u64,
    /// Whether this slot belongs to a guild channel (protected against single-turn DM eviction).
    is_guild: bool,
    /// Number of real chat turns that used this slot.
    chat_count: u64,
}

/// What [`State::chat`] found: a cold start a ping prevented.
#[derive(Debug, PartialEq)]
struct Save {
    tokens: u64,
}

impl Slot {
    fn is_cold(&self, now: DateTime<Utc>) -> bool {
        now >= self.last_use + CACHE_LIFETIME
    }

    /// When the next ping is due for this slot, or `None` when the cache has already
    /// expired or passed `stop_after` since the last chat.
    fn due(
        &self,
        now: DateTime<Utc>,
        after: TimeDelta,
        stop_after: TimeDelta,
    ) -> Option<DateTime<Utc>> {
        let stop_at = self.last_chat + stop_after;
        let at = self.last_use + after;
        if at > stop_at || now > stop_at || now >= self.last_use + CACHE_LIFETIME {
            return None;
        }
        Some(at)
    }
}

impl State {
    fn slot(&self, key: &str) -> Option<&Slot> {
        self.slots.iter().find(|s| s.key == key)
    }

    fn remove_slot(&mut self, key: &str) {
        self.slots.retain(|s| s.key != key);
    }

    /// A request with `body` starts at `now`. `chat` is a chat answer, which may create or
    /// move a slot; a chime-in only counts when it reads an existing warm entry. Returns a
    /// save when the cache would have gone cold without the pings.
    fn chat(
        &mut self,
        body: &Value,
        now: DateTime<Utc>,
        chat: bool,
        is_guild: bool,
    ) -> Option<Save> {
        let key = prefix_key(body);
        if let Some(slot) = self.slots.iter_mut().find(|s| s.key == key) {
            let save = (slot.prefix_tokens > 0
                && now - slot.last_chat >= CACHE_LIFETIME
                && slot
                    .last_ping
                    .is_some_and(|ping| now - ping < CACHE_LIFETIME && ping > slot.last_chat))
            .then_some(Save {
                tokens: slot.prefix_tokens,
            });
            slot.ping = ping_body(body);
            slot.last_use = now;
            slot.last_chat = now;
            if chat {
                slot.chat_count = slot.chat_count.saturating_add(1);
                slot.is_guild |= is_guild;
            }
            return save;
        }
        if !chat {
            return None;
        }

        if self.slots.len() >= MAX_SLOTS {
            let victim_idx = self
                .slots
                .iter()
                .enumerate()
                .max_by_key(|(_, s)| {
                    (
                        s.is_cold(now),
                        !s.is_guild,
                        s.chat_count <= 1,
                        Reverse(s.chat_count),
                        Reverse(s.last_chat),
                        Reverse(s.last_use),
                    )
                })
                .map(|(i, _)| i)?;
            let victim = &self.slots[victim_idx];
            // Single-turn DMs must not evict an established warm guild cache.
            if !is_guild && !victim.is_cold(now) && victim.is_guild && victim.chat_count > 1 {
                return None;
            }
            self.slots.swap_remove(victim_idx);
        }

        self.slots.push(Slot {
            ping: ping_body(body),
            key,
            last_use: now,
            last_chat: now,
            last_ping: None,
            prefix_tokens: 0,
            is_guild,
            chat_count: 1,
        });
        None
    }

    /// Records a ping that worked for `key`, if that slot is still tracked.
    fn record_ping(&mut self, key: &str, started: DateTime<Utc>, prefix_tokens: u64) {
        let Some(slot) = self.slots.iter_mut().find(|s| s.key == key) else {
            return;
        };
        // Chat may have used the cache while the ping was out; keep the later time.
        if slot.last_use < started {
            slot.last_use = started;
        }
        slot.last_ping = Some(started);
        slot.prefix_tokens = prefix_tokens;
    }

    /// Picks the slot with the earliest non-`None` [`Slot::due`] time.
    fn next_due(
        &self,
        now: DateTime<Utc>,
        after: TimeDelta,
        stop_after: TimeDelta,
    ) -> Option<(String, DateTime<Utc>)> {
        self.slots
            .iter()
            .filter_map(|slot| {
                slot.due(now, after, stop_after)
                    .map(|at| (slot.key.clone(), at))
            })
            .min_by_key(|(_, at)| *at)
    }
}

/// Which cache entry a request reads: its model, system prompt, tools, thinking and effort
/// settings and skills, but not the conversation or the container it runs in.
fn prefix_key(body: &Value) -> String {
    let parts = json!([
        body["model"],
        body["thinking"],
        body["output_config"],
        body["container"]["skills"],
    ]);
    messages::setup(&json!([body["system"], parts]), &body["tools"])
}

/// A ping for the prefix of `body`: the same model, prompt, tools and settings, one tiny
/// message, `max_tokens: 0` and no streaming (which `max_tokens: 0` doesn't allow). The
/// conversation's own cache marker is left out, so the ping writes nothing of its own.
fn ping_body(body: &Value) -> Value {
    let mut ping = json!({
        "model": body["model"],
        "max_tokens": 0,
        "system": body["system"],
        "tools": body["tools"],
        "thinking": body["thinking"],
        "output_config": body["output_config"],
        "messages": [{"role": "user", "content": "."}],
    });
    for key in ["fallbacks", "container"] {
        if let Some(value) = body.get(key) {
            ping[key] = value.clone();
        }
    }
    // Pings don't run code, so they never need a channel's container ID (skills stay).
    set_container(&mut ping, None);
    ping
}

/// The token counts of a non-streamed answer.
fn usage_of(answer: &Value) -> Usage {
    let usage = &answer["usage"];
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    Usage {
        input: count(&usage["input_tokens"]),
        cache_read: count(&usage["cache_read_input_tokens"]),
        cache_write: count(&usage["cache_creation_input_tokens"]),
        cache_write_1h: count(&usage["cache_creation"]["ephemeral_1h_input_tokens"]),
        output: count(&usage["output_tokens"]),
        web_searches: 0,
    }
}

impl KeepWarm {
    pub(super) fn new(sender: Sender, spend: Option<Spend>, minutes: u32, hours: u32) -> KeepWarm {
        KeepWarm {
            state: Arc::default(),
            sender,
            spend,
            after: TimeDelta::minutes(i64::from(minutes)),
            stop_after: TimeDelta::hours(i64::from(hours)),
        }
    }

    /// A request with `body` succeeded, having started at `now`. Only requests that cache
    /// their prompt for an hour count.
    pub(super) async fn used(&self, body: &Value, job: &str, now: DateTime<Utc>, is_guild: bool) {
        if body["system"][0]["cache_control"]["ttl"] != "1h" {
            return;
        }
        let save = self
            .state
            .lock()
            .unwrap()
            .chat(body, now, job == "chat", is_guild);
        let Some(save) = save else {
            return;
        };
        let model = body["model"].as_str().unwrap_or_default();
        let usd = price::hour_write_saved(save.tokens, model);
        info!(
            "the chat cache was still warm after a quiet hour thanks to the pings, saving ${usd:.3}"
        );
        self.count(now, move |conn, day| {
            conn.execute(
                "INSERT INTO claude_keep_warm (day, saves, saved_usd) VALUES (?1, 1, ?2)
                 ON CONFLICT(day) DO UPDATE SET saves = saves + 1, saved_usd = saved_usd + ?2",
                params![day, usd],
            )
        })
        .await;
    }

    /// Pings whenever one is due, until `shutdown` is cancelled.
    pub async fn run(self, timers: Timers, shutdown: CancellationToken) {
        let timer = timers.add("Chat cache warmth", "before the cache expires");
        let mut failures = 0;
        let mut last_failed_key: Option<String> = None;
        loop {
            let now = Utc::now();
            let next = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .next_due(now, self.after, self.stop_after);
            let wait = match &next {
                Some((_, at)) if *at <= now => Duration::ZERO,
                Some((_, at)) => (*at - now).to_std().unwrap_or_default(),
                None => {
                    failures = 0;
                    last_failed_key = None;
                    IDLE_CHECK
                }
            };
            if !wait.is_zero() {
                timer.next_at(
                    next.map(|(_, at)| at)
                        .unwrap_or(now + TimeDelta::minutes(5)),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(wait) => {}
                }
                // Chat may have used the cache meanwhile; look again.
                continue;
            }
            let Some((slot_key, _)) = next else {
                continue;
            };
            if last_failed_key.as_deref() != Some(slot_key.as_str()) {
                failures = 0;
            }
            timer.running();
            let result = tokio::select! {
                _ = shutdown.cancelled() => return,
                result = self.ping(&slot_key) => result,
            };
            match result {
                Ok(()) => {
                    failures = 0;
                    last_failed_key = None;
                }
                Err(err) if !super::super::fallback::retry_without_flex(&err) => {
                    // Non-transient error (OutOfCredit / 401 / 403): stop pinging this slot
                    // until a real chat request succeeds and calls `used()` again.
                    warn!("stopping chat cache keep-warm after non-retryable error: {err:#}");
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove_slot(&slot_key);
                    failures = 0;
                    last_failed_key = None;
                }
                Err(err) => {
                    let wait = RETRY_WAITS[failures.min(RETRY_WAITS.len() - 1)];
                    if failures == 0 {
                        warn!("keeping the chat cache warm failed: {err:#}");
                    }
                    last_failed_key = Some(slot_key);
                    failures += 1;
                    timer.sleeping(Duration::from_secs(wait));
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                    }
                }
            }
        }
    }

    /// Sends one ping for `key` and counts it.
    async fn ping(&self, key: &str) -> anyhow::Result<()> {
        let Some(body) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slot(key)
            .map(|slot| slot.ping.clone())
        else {
            return Ok(());
        };
        let started = Utc::now();
        let answer: Value = self.sender.messages(&body).await?.json().await?;
        let usage = usage_of(&answer);
        let model = answer["model"]
            .as_str()
            .or(body["model"].as_str())
            .unwrap_or_default();
        let usd = price::cost(&usage, model, false);
        let cold = usage.cache_write > 0;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_ping(key, started, usage.cache_read + usage.cache_write);
        if cold {
            warn!(
                "the chat cache had expired before the keep-warm ping ({} tokens written again); \
                 a smaller `keep_cache_warm_minutes` keeps it",
                usage.cache_write
            );
        } else {
            debug!(
                "kept the chat cache warm: read {} tokens for ${usd:.4}",
                usage.cache_read
            );
        }
        if let Some(spend) = &self.spend {
            let used = Used {
                usd,
                input: usage.input,
                cache_read: usage.cache_read,
                cache_write: usage.cache_write,
            };
            spend.add("keep_warm", used).await;
        }
        let cold = i64::from(cold);
        self.count(started, move |conn, day| {
            conn.execute(
                "INSERT INTO claude_keep_warm (day, pings, ping_usd, cold_pings) VALUES (?1, 1, ?2, ?3)
                 ON CONFLICT(day) DO UPDATE SET pings = pings + 1, ping_usd = ping_usd + ?2,
                     cold_pings = cold_pings + ?3",
                params![day, usd, cold],
            )
        })
        .await;
        Ok(())
    }

    /// Updates the row of `at`'s day. Errors are only logged.
    async fn count(
        &self,
        at: DateTime<Utc>,
        change: impl FnOnce(&rusqlite::Connection, &str) -> rusqlite::Result<usize> + Send + 'static,
    ) {
        let Some(spend) = &self.spend else {
            return;
        };
        let day = at.format("%Y-%m-%d").to_string();
        let result = spend.db().call(move |conn| Ok(change(conn, &day)?)).await;
        if let Err(err) = result {
            warn!("couldn't count the keep-warm ping: {err:#}");
        }
    }
}

/// This month's keep-warm numbers, for the status picture.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Month {
    pub pings: u64,
    pub ping_usd: f64,
    pub cold_pings: u64,
    pub saves: u64,
    pub saved_usd: f64,
}

impl Month {
    /// What the pings saved after paying for themselves.
    pub fn net_usd(&self) -> f64 {
        self.saved_usd - self.ping_usd
    }
}

/// The numbers from the start of `now`'s month (UTC).
pub async fn this_month(db: &Db, now: DateTime<Utc>) -> anyhow::Result<Month> {
    let from = now.format("%Y-%m-01").to_string();
    let month = db
        .call(move |conn| {
            Ok(conn.query_row(
                "SELECT coalesce(sum(pings), 0), coalesce(sum(ping_usd), 0),
                        coalesce(sum(cold_pings), 0), coalesce(sum(saves), 0),
                        coalesce(sum(saved_usd), 0)
                 FROM claude_keep_warm WHERE day >= ?1",
                [from],
                |row| {
                    Ok(Month {
                        pings: row.get(0)?,
                        ping_usd: row.get(1)?,
                        cold_pings: row.get(2)?,
                        saves: row.get(3)?,
                        saved_usd: row.get(4)?,
                    })
                },
            )?)
        })
        .await?;
    Ok(month)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_body(prompt: &str) -> Value {
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 32000,
            "stream": true,
            "system": [{"type": "text", "text": prompt, "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "tools": [{"name": "memory"}],
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "medium"},
            "messages": [{"role": "user", "content": "hi"}],
            "cache_control": {"type": "ephemeral"},
            "fallbacks": "default",
            "container": {"id": "c1", "skills": [{"skill_id": "pdf"}]},
        })
    }

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + TimeDelta::minutes(minutes)
    }

    const AFTER: TimeDelta = TimeDelta::minutes(58);
    const STOP: TimeDelta = TimeDelta::hours(36);

    #[test]
    fn the_ping_is_the_chat_request_without_its_conversation() {
        let ping = ping_body(&chat_body("Be nice."));
        assert_eq!(ping["max_tokens"], 0);
        assert!(ping.get("stream").is_none());
        assert!(ping.get("cache_control").is_none());
        assert_eq!(ping["messages"], json!([{"role": "user", "content": "."}]));
        assert_eq!(ping["system"], chat_body("Be nice.")["system"]);
        assert_eq!(ping["fallbacks"], "default");
        assert!(ping["container"].get("id").is_none());
        assert_eq!(ping["container"]["skills"], json!([{"skill_id": "pdf"}]));
        // Without skills, stripping the container ID drops the container object too.
        let mut id_only = chat_body("Be nice.");
        id_only["container"] = json!({"id": "c1"});
        assert!(ping_body(&id_only).get("container").is_none());
        // The ping reads the same cache entry as chat.
        assert_eq!(prefix_key(&ping), prefix_key(&chat_body("Be nice.")));
        assert_ne!(prefix_key(&ping), prefix_key(&chat_body("Be kind.")));
        // Another container doesn't make another entry.
        let mut other = chat_body("Be nice.");
        other["container"]["id"] = json!("c2");
        assert_eq!(prefix_key(&other), prefix_key(&ping));
    }

    #[test]
    fn pings_are_due_58_minutes_after_the_last_use() {
        let mut state = State::default();
        assert_eq!(state.next_due(at(0), AFTER, STOP), None);
        state.chat(&chat_body("Be nice."), at(0), true, true);
        let key = prefix_key(&chat_body("Be nice."));
        assert_eq!(
            state.next_due(at(0), AFTER, STOP),
            Some((key.clone(), at(58)))
        );
        // Chat at minute 30 pushes the ping back.
        state.chat(&chat_body("Be nice."), at(30), true, true);
        assert_eq!(
            state.next_due(at(30), AFTER, STOP),
            Some((key.clone(), at(88)))
        );
        // A ping counts as a use too.
        state.slots[0].last_use = at(88);
        assert_eq!(
            state.next_due(at(88), AFTER, STOP),
            Some((key.clone(), at(146)))
        );
        // It stops 36 hours after the last chat (minute 30): a ping due at minute 2158
        // still goes, one due at 2218 doesn't.
        state.slots[0].last_use = at(2100);
        assert_eq!(state.next_due(at(2100), AFTER, STOP), Some((key, at(2158))));
        state.slots[0].last_use = at(2160);
        assert_eq!(state.next_due(at(2160), AFTER, STOP), None);
    }

    #[test]
    fn failed_pings_stop_once_cold_or_past_stop_time() {
        let mut state = State::default();
        state.chat(&chat_body("Be nice."), at(0), true, true);
        let key = prefix_key(&chat_body("Be nice."));
        // One minute late (59m): still warm, worth retrying.
        assert_eq!(
            state.next_due(at(59), AFTER, STOP),
            Some((key.clone(), at(58)))
        );
        // At 60m the cache is already cold: stop retrying instead of rewriting it.
        assert_eq!(state.next_due(at(60), AFTER, STOP), None);

        // Past the 36-hour stop time (minute 2160): stop retrying even if still under 60m
        // since the last use.
        state.slots[0].last_use = at(2102);
        assert_eq!(state.next_due(at(2160), AFTER, STOP), Some((key, at(2160))));
        assert_eq!(state.next_due(at(2161), AFTER, STOP), None);
    }

    #[test]
    fn stale_ping_does_not_overwrite_a_newer_prompt_state() {
        let mut state = State::default();
        state.chat(&chat_body("Be nice."), at(0), true, true);
        let old_key = prefix_key(&chat_body("Be nice."));
        // Chat in another prompt opens a second slot; recording a ping for old_key only
        // touches old_key and never touches the newer slot, and an unknown key is ignored.
        state.chat(&chat_body("Be kind."), at(59), true, true);
        let new_key = prefix_key(&chat_body("Be kind."));
        state.record_ping("missing-key", at(58), 14_000);
        assert_eq!(state.slot(&new_key).unwrap().last_ping, None);
        assert_eq!(state.slot(&new_key).unwrap().prefix_tokens, 0);
        assert_eq!(state.slot(&new_key).unwrap().last_use, at(59));

        state.record_ping(&old_key, at(58), 14_000);
        assert_eq!(state.slot(&old_key).unwrap().last_ping, Some(at(58)));
        assert_eq!(state.slot(&new_key).unwrap().last_ping, None);

        // A ping for the new key updates its state while keeping a newer `last_use`.
        state.record_ping(&new_key, at(58), 15_000);
        assert_eq!(state.slot(&new_key).unwrap().last_ping, Some(at(58)));
        assert_eq!(state.slot(&new_key).unwrap().prefix_tokens, 15_000);
        assert_eq!(state.slot(&new_key).unwrap().last_use, at(59));
        state.record_ping(&new_key, at(117), 15_000);
        assert_eq!(state.slot(&new_key).unwrap().last_use, at(117));
    }

    #[test]
    fn a_chat_after_a_quiet_hour_counts_as_saved() {
        let mut state = State::default();
        assert_eq!(state.chat(&chat_body("Be nice."), at(0), true, true), None);
        // Within the hour, the cache was warm anyway.
        assert_eq!(state.chat(&chat_body("Be nice."), at(40), true, true), None);
        // Pinged at 98 and 156; chat at 170 found it warm.
        state.slots[0].last_ping = Some(at(156));
        state.slots[0].last_use = at(156);
        state.slots[0].prefix_tokens = 14_000;
        assert_eq!(
            state.chat(&chat_body("Be nice."), at(170), true, true),
            Some(Save { tokens: 14_000 })
        );
        // The next one, 10 minutes later, is ordinary.
        assert_eq!(
            state.chat(&chat_body("Be nice."), at(180), true, true),
            None
        );
    }

    #[test]
    fn no_save_without_a_ping_or_with_another_prompt() {
        let mut state = State::default();
        state.chat(&chat_body("Be nice."), at(0), true, true);
        state.slots[0].prefix_tokens = 14_000;
        // Two hours later with no ping: it was cold.
        assert_eq!(
            state.chat(&chat_body("Be nice."), at(120), true, true),
            None
        );
        // A ping older than an hour didn't keep it.
        state.slots[0].last_ping = Some(at(150));
        assert_eq!(
            state.chat(&chat_body("Be nice."), at(240), true, true),
            None
        );
        // A new prompt starts a second slot rather than claiming a save on the first.
        state.slots[0].last_ping = Some(at(298));
        assert_eq!(
            state.chat(&chat_body("Be kind."), at(310), true, true),
            None
        );
        let new_key = prefix_key(&chat_body("Be kind."));
        assert_eq!(state.slot(&new_key).unwrap().prefix_tokens, 0);
        assert_eq!(
            state.slot(&new_key).unwrap().ping["system"][0]["text"],
            "Be kind."
        );
    }

    #[test]
    fn chime_ins_count_only_on_the_same_prompt() {
        let mut state = State::default();
        // Before any chat there's nothing to match.
        assert_eq!(state.chat(&chat_body("Be nice."), at(0), false, true), None);
        assert_eq!(state.next_due(at(0), AFTER, STOP), None);
        state.chat(&chat_body("Be nice."), at(0), true, true);
        let key = prefix_key(&chat_body("Be nice."));
        // The same prompt and tools: it pushes the ping back.
        state.chat(&chat_body("Be nice."), at(20), false, true);
        assert_eq!(
            state.next_due(at(20), AFTER, STOP),
            Some((key.clone(), at(78)))
        );
        // Another prompt: another cache entry, so a chime-in neither counts nor opens a slot.
        state.chat(&chat_body("Chime in."), at(40), false, true);
        assert_eq!(state.slots.len(), 1);
        assert_eq!(state.next_due(at(40), AFTER, STOP), Some((key, at(78))));
        assert_eq!(state.slots[0].ping["system"][0]["text"], "Be nice.");
    }

    #[test]
    fn multi_slot_tracks_up_to_three_and_protects_established_guilds_from_dm_eviction() {
        let mut state = State::default();
        // Guild A: established (chat_count = 3).
        let g1 = chat_body("Guild 1");
        let k1 = prefix_key(&g1);
        state.chat(&g1, at(0), true, true);
        state.chat(&g1, at(10), true, true);
        state.chat(&g1, at(20), true, true);
        // Guild B: established (chat_count = 2).
        let g2 = chat_body("Guild 2");
        let k2 = prefix_key(&g2);
        state.chat(&g2, at(5), true, true);
        state.chat(&g2, at(15), true, true);
        // Single-turn DM 1.
        let dm1 = chat_body("DM 1");
        let kd1 = prefix_key(&dm1);
        state.chat(&dm1, at(25), true, false);

        assert_eq!(state.slots.len(), MAX_SLOTS);
        // Soonest due slot is Guild B (last_use = at(15) -> due at(73)).
        assert_eq!(
            state.next_due(at(26), AFTER, STOP),
            Some((k2.clone(), at(73)))
        );

        // Another single-turn DM arrives: it evicts DM 1 rather than Guild A or Guild B.
        let dm2 = chat_body("DM 2");
        let kd2 = prefix_key(&dm2);
        state.chat(&dm2, at(30), true, false);
        assert_eq!(state.slots.len(), MAX_SLOTS);
        assert!(state.slot(&k1).is_some());
        assert!(state.slot(&k2).is_some());
        assert!(state.slot(&kd1).is_none());
        assert!(state.slot(&kd2).is_some());

        // Replace DM 2 with Guild C so all 3 slots are established guilds.
        state.slots.retain(|s| s.key != kd2);
        let g3 = chat_body("Guild 3");
        let k3 = prefix_key(&g3);
        state.chat(&g3, at(28), true, true);
        state.chat(&g3, at(32), true, true);
        assert_eq!(state.slots.len(), 3);

        // A brand-new single-turn DM while all 3 guild slots are warm and established
        // cannot evict any of them.
        let dm3 = chat_body("Single-turn DM");
        state.chat(&dm3, at(35), true, false);
        assert!(state.slot(&k1).is_some());
        assert!(state.slot(&k2).is_some());
        assert!(state.slot(&k3).is_some());
        assert!(state.slot(&prefix_key(&dm3)).is_none());

        // Once Guild B goes cold (> 60m idle), the DM can take its stale slot.
        let dm4 = chat_body("DM after cold guild");
        state.chat(&dm4, at(80), true, false);
        assert!(state.slot(&k1).is_some());
        assert!(state.slot(&k2).is_none());
        assert!(state.slot(&k3).is_some());
        assert!(state.slot(&prefix_key(&dm4)).is_some());
    }

    #[test]
    fn reads_the_usage_of_a_ping() {
        let answer = json!({
            "model": "claude-opus-5-5",
            "content": [],
            "stop_reason": "max_tokens",
            "usage": {
                "input_tokens": 3,
                "cache_read_input_tokens": 14000,
                "cache_creation_input_tokens": 0,
                "output_tokens": 0,
            },
        });
        let usage = usage_of(&answer);
        assert_eq!(usage.cache_read, 14_000);
        assert_eq!(usage.cache_write, 0);
        // 14k read at $0.20 and 3 at $4.
        let usd = price::cost(&usage, "claude-opus-5-5", false);
        assert!((usd - 0.002_812).abs() < 1e-9, "{usd}");
    }

    #[tokio::test]
    async fn counts_pings_and_saves_per_month() {
        let db = Db::open_in_memory().await.unwrap();
        db.call(|conn| {
            crate::core::db::migrate(conn, "claude_keep_warm", MIGRATIONS)?;
            conn.execute_batch(
                "INSERT INTO claude_keep_warm VALUES ('2026-09-30', 9, 0.025, 0, 0, 0);
                 INSERT INTO claude_keep_warm VALUES ('2026-10-01', 20, 0.056, 1, 2, 0.218);
                 INSERT INTO claude_keep_warm VALUES ('2026-10-02', 10, 0.028, 0, 1, 0.109);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-11T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let month = this_month(&db, now).await.unwrap();
        assert_eq!(month.pings, 30);
        assert_eq!(month.cold_pings, 1);
        assert_eq!(month.saves, 3);
        assert!((month.net_usd() - (0.327 - 0.084)).abs() < 1e-9);
    }
}
