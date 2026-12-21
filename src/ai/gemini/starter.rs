//! Starters: one stored interaction per system prompt and tool list, that every new
//! conversation continues from, so Gemini's cache can reuse their tokens.
//!
//! Gemini only caches by itself (the Interactions API has no cache key or explicit cache),
//! and on Gemini 4 it caches a stored *previous request*: a follow-up with
//! `previous_interaction_id` reads everything but the last 2,050 tokens of it from the
//! cache. A brand-new conversation has no previous request, so it almost never hit the
//! cache (about 1 time in 15 in tests on 2026-11-21), although the system prompt and
//! tools (about 7,300 tokens) are the same every time.
//!
//! So the first request of a conversation continues a starter instead: an interaction
//! made once with the same system prompt and tools and a short fixed message. In tests,
//! 36 of 40 new questions then got about 5,300 tokens from the cache. The first one after
//! a new starter always misses (the cache is written a few seconds after a request uses
//! it), and the cache is gone after about 5 quiet minutes, so this helps busy stretches.
//!
//! Starters are kept in memory, by a hash of the model, system prompt and tools; a restart
//! or a changed prompt makes a new one (one small request). Gemini keeps them 55 days.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::OnceCell;

/// The message a starter holds. The model reads it (and its "ok") at the start of every
/// conversation, so it says what it is.
pub const STARTER_MESSAGE: &str =
    "(This only opens the conversation; the real messages come next. Reply with just: ok)";

/// Maximum number of starter interactions retained in memory.
const MAX_STARTERS: usize = 64;

#[derive(Default, Debug, Clone, PartialEq)]
pub(super) struct StarterCache {
    pub(super) by_key: HashMap<u64, String>,
    order: VecDeque<u64>,
}

/// The starter of each system prompt and tool list, by [`key`].
#[derive(Default)]
pub struct Starters {
    pub(super) ids: Mutex<StarterCache>,
    inflight: Mutex<HashMap<u64, Arc<OnceCell<Option<String>>>>>,
}

struct InflightGuard<'a> {
    inflight: &'a Mutex<HashMap<u64, Arc<OnceCell<Option<String>>>>>,
    key: u64,
    cell: Arc<OnceCell<Option<String>>>,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&self.key)
            && Arc::ptr_eq(existing, &self.cell)
            && (self.cell.initialized() || Arc::strong_count(&self.cell) <= 2)
        {
            map.remove(&self.key);
        }
    }
}

impl Starters {
    pub fn get(&self, key: u64) -> Option<String> {
        let mut cache = self.ids.lock().unwrap();
        let id = cache.by_key.get(&key)?.clone();
        cache.order.retain(|k| *k != key);
        cache.order.push_back(key);
        Some(id)
    }

    /// Returns the cached starter for `key` or deduplicates concurrent creation across tasks
    /// sharing the same `key` (singleflight). Failed creations (`None`) are not cached so
    /// subsequent callers can retry.
    pub async fn get_or_init<F, Fut>(&self, key: u64, make: F) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        if let Some(id) = self.get(key) {
            return Some(id);
        }
        let guard = InflightGuard {
            inflight: &self.inflight,
            key,
            cell: {
                let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                map.entry(key)
                    .or_insert_with(|| Arc::new(OnceCell::new()))
                    .clone()
            },
        };
        let created = guard
            .cell
            .get_or_init(|| async {
                let id = make().await;
                if let Some(id) = &id {
                    self.insert(key, id.clone());
                }
                id
            })
            .await;
        created.clone()
    }

    pub fn insert(&self, key: u64, id: String) {
        let mut cache = self.ids.lock().unwrap();
        let existed = cache.by_key.insert(key, id).is_some();
        if existed {
            cache.order.retain(|k| *k != key);
            cache.order.push_back(key);
            return;
        }
        cache.order.push_back(key);
        while cache.by_key.len() > MAX_STARTERS {
            if let Some(oldest) = cache.order.pop_front() {
                cache.by_key.remove(&oldest);
            }
        }
    }

    /// Forgets a starter Gemini no longer has, so the next request makes a new one.
    pub fn forget(&self, key: u64) {
        let mut cache = self.ids.lock().unwrap();
        if cache.by_key.remove(&key).is_some() {
            cache.order.retain(|k| *k != key);
        }
    }
}

/// What a request's starter depends on: its model, system prompt and tools. Requests
/// that share these share a starter.
pub fn key(body: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    body["model"].to_string().hash(&mut hasher);
    body["system_instruction"].to_string().hash(&mut hasher);
    body["tools"].to_string().hash(&mut hasher);
    hasher.finish()
}

/// The request that makes a starter: the same model, system prompt and tools as `body`,
/// with [`STARTER_MESSAGE`], stored, not streamed, thinking little and calling no tools.
pub fn body(body: &Value) -> Value {
    json!({
        "model": body["model"],
        "system_instruction": body["system_instruction"],
        "tools": body["tools"],
        "input": STARTER_MESSAGE,
        "generation_config": {"thinking_level": "low", "tool_choice": "none"},
        "store": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starters_follow_the_prompt_and_tools() {
        let chat = json!({"model": "m", "system_instruction": "Be nice.", "tools": [{"type": "google_search"}],
            "input": [{"type": "user_input"}], "stream": true});
        // The input and the rest don't matter; the model, prompt and tools do.
        let other_question = json!({"model": "m", "system_instruction": "Be nice.", "tools": [{"type": "google_search"}],
            "input": "hi"});
        assert_eq!(key(&chat), key(&other_question));
        let fewer_tools = json!({"model": "m", "system_instruction": "Be nice.", "tools": []});
        assert_ne!(key(&chat), key(&fewer_tools));

        let starter = body(&chat);
        assert_eq!(starter["input"], STARTER_MESSAGE);
        assert_eq!(starter["tools"], chat["tools"]);
        assert_eq!(starter["store"], true);
        assert!(starter.get("stream").is_none());
        assert_eq!(starter["generation_config"]["tool_choice"], "none");
    }

    #[test]
    fn starters_cache_caps_at_64_with_lru_eviction() {
        let starters = Starters::default();
        for i in 0..MAX_STARTERS as u64 {
            starters.insert(i, format!("id_{i}"));
        }
        assert_eq!(starters.ids.lock().unwrap().by_key.len(), MAX_STARTERS);
        // Touch key 0 so it becomes most recently used; key 1 should be evicted next.
        assert_eq!(starters.get(0).as_deref(), Some("id_0"));
        starters.insert(999, "id_999".into());
        assert_eq!(starters.ids.lock().unwrap().by_key.len(), MAX_STARTERS);
        assert_eq!(starters.get(0).as_deref(), Some("id_0"));
        assert_eq!(starters.get(1), None);
        assert_eq!(starters.get(999).as_deref(), Some("id_999"));
    }

    #[tokio::test]
    async fn get_or_init_deduplicates_concurrent_starter_creation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let starters = Arc::new(Starters::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let starters = starters.clone();
            let calls = calls.clone();
            handles.push(tokio::spawn(async move {
                starters
                    .get_or_init(42, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        Some("starter_42".into())
                    })
                    .await
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap().as_deref(), Some("starter_42"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Failures return None without poisoning future attempts.
        assert_eq!(starters.get_or_init(99, || async { None }).await, None);
        assert_eq!(
            starters
                .get_or_init(99, || async { Some("starter_99".into()) })
                .await
                .as_deref(),
            Some("starter_99")
        );
    }

    #[tokio::test]
    async fn cancelling_lone_get_or_init_removes_uninitialized_inflight_entry() {
        use tokio::sync::Notify;

        let starters = Arc::new(Starters::default());
        let entered = Arc::new(Notify::new());
        let entered_clone = entered.clone();
        let starters_clone = starters.clone();
        let fut = starters_clone.get_or_init(777, || async move {
            entered_clone.notify_one();
            std::future::pending::<Option<String>>().await
        });

        tokio::select! {
            _ = fut => panic!("pending future should not resolve"),
            _ = entered.notified() => {}
        }

        // Wait one tick for fut drop -> InflightGuard::drop to run cleanly.
        assert!(
            !starters.inflight.lock().unwrap().contains_key(&777),
            "cancelling the lone inflight caller must remove the uninitialized OnceCell"
        );

        // Subsequent call creates starter cleanly instead of seeing stale/broken inflight state.
        assert_eq!(
            starters
                .get_or_init(777, || async { Some("starter_777".into()) })
                .await
                .as_deref(),
            Some("starter_777")
        );
    }
}
