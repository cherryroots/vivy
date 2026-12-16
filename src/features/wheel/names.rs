//! Display names for the picture, menus and chat tool. The wheel stores only user IDs, so
//! names are looked up when a round is shown. Without the members intent each name is a
//! request to Discord, and a server's worth of them can take longer than the 3 seconds an
//! interaction waits. So names are kept: a name older than a few minutes is still shown,
//! and refreshed in the background for next time. [`warm`] looks up the players of every
//! game when the bot starts.
//!
//! A name a player chose with the Change Name button wins over their Discord name.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::task::JoinSet;
use tracing::warn;

use super::store;
use super::ui::Names;
use crate::core::BotCtx;
use crate::util::discord::{GuildId, UserId, display_name, get_user};

/// After this a name is looked up again, in the background.
const FRESH: Duration = Duration::from_secs(10 * 60);
/// Maximum lifetime of a cached name before it is treated as expired and evicted.
const KNOWN_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Maximum number of `(GuildId, u64)` entries kept in [`KNOWN`].
const MAX_KNOWN_NAMES: usize = 2048;

/// A name and when it was looked up, by server and user.
type Known = HashMap<(GuildId, u64), (String, Instant)>;

/// Names looked up so far.
static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);

fn cache_insert(known: &mut Known, key: (GuildId, u64), name: String, now: Instant) {
    known.retain(|_, (_, at)| now.saturating_duration_since(*at) < KNOWN_TTL);
    known.insert(key, (name, now));
    while known.len() > MAX_KNOWN_NAMES {
        let Some(oldest_key) = known.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| *k) else {
            break;
        };
        known.remove(&oldest_key);
    }
}

/// The name each user chose for the wheel, or else their server nickname (or global name,
/// or username). Only users never seen before are waited for.
pub async fn lookup(ctx: &BotCtx, guild: GuildId, users: &[u64]) -> Names {
    let chosen = ctx
        .db
        .read(move |conn| Ok(store::chosen_names(conn, guild.get())?))
        .await
        .unwrap_or_else(|e| {
            warn!("couldn't read the chosen names: {e:#}");
            Names::new()
        });
    let mut names = Names::new();
    let mut missing = Vec::new();
    let mut stale = Vec::new();
    {
        let mut known = KNOWN.lock().expect("name cache poisoned");
        let now = Instant::now();
        known.retain(|_, (_, at)| now.saturating_duration_since(*at) < KNOWN_TTL);
        for &user in users {
            if let Some(name) = chosen.get(&user) {
                names.insert(user, name.clone());
                continue;
            }
            match known.get(&(guild, user)) {
                Some((name, at)) => {
                    names.insert(user, name.clone());
                    if now.saturating_duration_since(*at) > FRESH && !stale.contains(&user) {
                        stale.push(user);
                    }
                }
                None if !missing.contains(&user) => missing.push(user),
                None => {}
            }
        }
    }

    if !stale.is_empty() {
        let ctx = ctx.clone();
        tokio::spawn(async move { fetch_all(&ctx, guild, stale).await });
    }
    names.extend(fetch_all(ctx, guild, missing).await);
    names
}

/// Looks the users up and remembers their names.
pub async fn warm(ctx: &BotCtx, guild: GuildId, users: Vec<u64>) {
    fetch_all(ctx, guild, users).await;
}

/// Looks the users up at the same time and remembers their names.
async fn fetch_all(ctx: &BotCtx, guild: GuildId, users: Vec<u64>) -> Names {
    let mut lookups = JoinSet::new();
    for user in users {
        let ctx = ctx.clone();
        lookups.spawn(async move { (user, fetch(&ctx, guild, user).await) });
    }
    let found = lookups.join_all().await;

    let mut known = KNOWN.lock().expect("name cache poisoned");
    let now = Instant::now();
    for (user, name) in &found {
        cache_insert(&mut known, (guild, *user), name.clone(), now);
    }
    found.into_iter().collect()
}

async fn fetch(ctx: &BotCtx, guild: GuildId, user: u64) -> String {
    let id = UserId::new(user);
    // Checks the cache first, then asks Discord.
    if let Some(name) = ctx.member_name(guild, id).await {
        return name;
    }
    // Someone who left the server.
    match get_user(&ctx.http, id).await {
        Ok(user) => display_name(&user).to_string(),
        Err(_) => format!("Unknown ({user})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_cache_evicts_expired_then_oldest_up_to_cap() {
        let mut known = Known::new();
        let guild = GuildId::new(1);
        let now = Instant::now();

        // Expired entry (> 6h old) is evicted on next insert even before hitting 2048.
        if let Some(old_ts) = now.checked_sub(KNOWN_TTL + Duration::from_secs(60)) {
            known.insert((guild, 999_999), ("OldName".into(), old_ts));
            cache_insert(&mut known, (guild, 1), "Fresh".into(), now);
            assert!(!known.contains_key(&(guild, 999_999)));
            assert!(known.contains_key(&(guild, 1)));
        }

        // Fill past MAX_KNOWN_NAMES with monotonically increasing timestamps; oldest are evicted.
        known.clear();
        for idx in 0..(MAX_KNOWN_NAMES as u64 + 10) {
            let ts = now + Duration::from_millis(idx);
            cache_insert(&mut known, (guild, idx), format!("User{idx}"), ts);
        }
        assert_eq!(known.len(), MAX_KNOWN_NAMES);
        for evicted in 0..10 {
            assert!(!known.contains_key(&(guild, evicted)));
        }
        for retained in 10..(MAX_KNOWN_NAMES as u64 + 10) {
            assert!(known.contains_key(&(guild, retained)));
        }
    }
}
