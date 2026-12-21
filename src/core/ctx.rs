//! `BotCtx`: the shared services every feature handler receives.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use chrono::{DateTime, Utc};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::warn;
use twilight_cache_inmemory::InMemoryCache;
use twilight_model::guild::PremiumTier;
use twilight_model::oauth::team::TeamMembershipState;
use twilight_util::permission_calculator::PermissionCalculator;

use super::config::{Config, Gate};
use super::db::Db;
use super::gateway::Gateway;
use super::interaction::FeatureCommand;
use super::{BotEvent, Feature, Timers};
use crate::ai::Ai;
use crate::util::discord::{
    ApplicationId, Channel, ChannelId, GuildId, Http, Permissions, Role, RoleId, UserId,
    get_channel, get_member, member_display_name, member_name,
};

/// Cheap to clone: every field is a handle to something shared.
#[derive(Clone)]
pub struct BotCtx {
    /// Discord's REST API: send messages, edit them, respond to interactions.
    pub http: Arc<Http>,
    /// What the gateway has told us about servers, channels and users.
    pub cache: Arc<InMemoryCache>,
    /// The gateway connections, for the status line and latency.
    pub gateway: Arc<Gateway>,
    /// The bot's Discord application, which interactions are answered as.
    pub application_id: ApplicationId,
    /// Every feature's slash commands.
    pub commands: Arc<Vec<FeatureCommand>>,
    pub db: Db,
    pub config: Arc<Config>,
    /// AI models (chat, and one-off calls any feature can make).
    pub ai: Ai,
    /// For downloading files from the web (attachments, links). Shares connections.
    pub web: reqwest::Client,
    /// Publish with [`BotCtx::publish`]; the dispatcher delivers to every feature.
    pub events: broadcast::Sender<BotEvent>,
    /// Cancelled when the bot shuts down. Background tasks stop when they see it.
    pub shutdown: CancellationToken,
    /// Background tasks. Shutdown waits for them, so they can finish what they're doing.
    pub tasks: TaskTracker,
    /// When each background loop last ran and runs next, for the status picture.
    pub timers: Timers,
    /// Every feature, in the order of `features::all()`.
    pub features: Arc<Vec<Arc<dyn Feature>>>,
    pub bot_id: UserId,
    /// The bot's username, like "Vivy".
    pub bot_name: String,
    /// Who owns the bot's Discord application: its owner, or the members of the team that
    /// owns it. Read once at startup with [`app_owners`].
    pub app_owners: Arc<Vec<UserId>>,
    pub started_at: DateTime<Utc>,
}

impl BotCtx {
    /// Sends an event to every feature's `on_bot_event`.
    pub fn publish(&self, event: BotEvent) {
        // `send` only fails when nobody is subscribed, which is fine.
        let _ = self.events.send(event);
    }

    pub fn gate(&self, feature: &str) -> &Gate {
        self.config.gate(feature)
    }

    /// Whether `feature` may run in this server (`None` in DMs) and channel. Use this rather
    /// than `gate(..).allows(..)`: it also applies the gate of a thread's parent channel.
    pub fn allows(&self, feature: &str, guild: Option<GuildId>, channel: ChannelId) -> bool {
        self.allows_with_parent(feature, guild, channel, None)
    }

    /// Like [`BotCtx::allows`], using a known thread `parent` (such as from an interaction's
    /// channel payload) before falling back to the gateway cache. Archived or uncached threads
    /// aren't in the cache, so passing the parent keeps channel gates working there too.
    pub fn allows_with_parent(
        &self,
        feature: &str,
        guild: Option<GuildId>,
        channel: ChannelId,
        parent: Option<ChannelId>,
    ) -> bool {
        let parent = resolve_thread_parent(&self.cache, guild, channel, parent);
        self.gate(feature).allows(guild, channel, parent)
    }

    /// The channel a thread is in, or `None` when `channel` isn't a thread the cache knows.
    pub fn thread_parent(&self, guild: Option<GuildId>, channel: ChannelId) -> Option<ChannelId> {
        resolve_thread_parent(&self.cache, guild, channel, None)
    }

    /// Whether deciding channel gates for `channel` needs a REST `get_channel` lookup because
    /// the channel is not in the gateway cache or memoized parent table, and a relevant feature
    /// configures `channels` or `deny_channels`.
    pub fn needs_thread_parent_lookup(
        &self,
        guild: Option<GuildId>,
        channel: ChannelId,
        feature: Option<&str>,
    ) -> bool {
        if guild.is_none()
            || self.cache.channel(channel).is_some()
            || cached_thread_parent(channel).is_some()
        {
            return false;
        }
        match feature {
            Some(name) => gate_filters_channels(self.gate(name)),
            None => self.features.iter().any(|f| {
                let gate = self.gate(f.name());
                gate.enabled && gate_filters_channels(gate)
            }),
        }
    }

    /// Resolves a thread's parent channel, falling back to a memoized REST `get_channel` call
    /// when `guild.is_some()` and `channel` isn't in the gateway cache (for example archived or
    /// evicted threads).
    pub async fn resolve_thread_parent_async(
        &self,
        guild: Option<GuildId>,
        channel: ChannelId,
        known_parent: Option<ChannelId>,
    ) -> Option<ChannelId> {
        guild?;
        if known_parent.is_some() {
            return known_parent;
        }
        if let Some(cached) = self.cache.channel(channel) {
            return cached
                .kind
                .is_thread()
                .then_some(cached.parent_id)
                .flatten();
        }
        if let Some(parent) = cached_thread_parent(channel) {
            return parent;
        }
        match get_channel(&self.http, channel).await {
            Ok(ch) => {
                let parent = ch.kind.is_thread().then_some(ch.parent_id).flatten();
                remember_thread_parent(channel, parent);
                parent
            }
            Err(err) => {
                warn!(
                    %channel,
                    "couldn't fetch uncached channel to check thread parent gate: {err:#}"
                );
                None
            }
        }
    }

    /// Async version of [`BotCtx::allows`] that fetches an uncached/archived thread's parent
    /// via REST (memoized) when `feature` configures `channels` or `deny_channels`.
    pub async fn allows_async(
        &self,
        feature: &str,
        guild: Option<GuildId>,
        channel: ChannelId,
    ) -> bool {
        self.allows_with_parent_async(feature, guild, channel, None)
            .await
    }

    /// Async version of [`BotCtx::allows_with_parent`] with memoized REST fallback for
    /// uncached/archived threads.
    pub async fn allows_with_parent_async(
        &self,
        feature: &str,
        guild: Option<GuildId>,
        channel: ChannelId,
        parent: Option<ChannelId>,
    ) -> bool {
        let parent =
            if parent.is_none() && self.needs_thread_parent_lookup(guild, channel, Some(feature)) {
                self.resolve_thread_parent_async(guild, channel, None).await
            } else {
                resolve_thread_parent(&self.cache, guild, channel, parent)
            };
        self.gate(feature).allows(guild, channel, parent)
    }

    /// A channel's or thread's name, from the cache. `None` when the cache doesn't know it.
    pub fn channel_name(&self, guild: GuildId, channel: ChannelId) -> Option<String> {
        let channel = self.cache.channel(channel)?;
        if channel.guild_id != Some(guild) {
            return None;
        }
        channel.name.clone()
    }

    /// Maximum Discord file attachment size for `guild` based on its boost tier:
    /// 20 MiB default (no boost / Tier 1 / DM), 50 MiB for Tier 2, 100 MiB for Tier 3.
    pub fn upload_limit(&self, guild: Option<GuildId>) -> usize {
        const MIB: usize = 1024 * 1024;
        let tier = guild
            .and_then(|id| self.cache.guild(id))
            .map(|g| g.premium_tier());
        upload_limit_for_tier(tier) * MIB
    }

    /// The name a member goes by in a server, from the cache, else asked from Discord.
    /// `None` when they aren't in the server (or Discord can't be asked).
    pub async fn member_name(&self, guild: GuildId, user: UserId) -> Option<String> {
        if let Some(member) = self.cache.member(guild, user)
            && let Some(cached) = self.cache.user(user)
        {
            return Some(member_name(member.nick(), &cached).to_string());
        }
        let member = get_member(&self.http, guild, user).await.ok()?;
        Some(member_display_name(&member).to_string())
    }

    /// Sets the bot's custom status, the line under its name, on every gateway connection.
    /// The servers the bot is in, from the cache.
    pub fn guild_ids(&self) -> Vec<GuildId> {
        self.cache
            .iter()
            .guilds()
            .map(|guild| *guild.key())
            .collect()
    }

    /// The server's channels and threads from the cache.
    pub fn guild_channels(&self, guild: GuildId) -> Vec<Channel> {
        let Some(ids) = self.cache.guild_channels(guild) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|&id| self.cache.channel(id).map(|c| c.clone()))
            .collect()
    }

    /// The server's roles from the cache.
    pub fn guild_roles(&self, guild: GuildId) -> Vec<Role> {
        let Some(ids) = self.cache.guild_roles(guild) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|&id| self.cache.role(id).map(|r| r.resource().clone()))
            .collect()
    }

    /// Visits each cached channel/thread in `guild` without cloning `Channel` structs.
    pub fn visit_guild_channels(&self, guild: GuildId, mut f: impl FnMut(&Channel)) {
        let Some(ids) = self.cache.guild_channels(guild) else {
            return;
        };
        for &id in ids.iter() {
            if let Some(channel) = self.cache.channel(id) {
                f(&channel);
            }
        }
    }

    /// Visits each cached role in `guild` without cloning `Role` structs.
    pub fn visit_guild_roles(&self, guild: GuildId, mut f: impl FnMut(&Role)) {
        let Some(ids) = self.cache.guild_roles(guild) else {
            return;
        };
        for &id in ids.iter() {
            if let Some(role) = self.cache.role(id) {
                f(role.resource());
            }
        }
    }

    /// What someone with `roles` may do in `channel`, worked out from the cached roles
    /// and the channel's overwrites, the way Discord does. A thread has its parent
    /// channel's permissions, so pass the parent. `None` when the server isn't cached.
    pub fn permissions_in(
        &self,
        guild: GuildId,
        user: UserId,
        roles: &[RoleId],
        channel: &Channel,
    ) -> Option<Permissions> {
        let owner = self.cache.guild(guild)?.owner_id();
        // The @everyone role has the server's ID.
        let everyone = self.cache.role(guild.cast())?.resource().permissions;
        let roles: Vec<(RoleId, Permissions)> = roles
            .iter()
            .filter_map(|&id| Some((id, self.cache.role(id)?.resource().permissions)))
            .collect();
        let overwrites = channel.permission_overwrites.as_deref().unwrap_or_default();
        Some(
            PermissionCalculator::new(guild, user, everyone, &roles)
                .owner_id(owner)
                .in_channel(channel.kind, overwrites),
        )
    }

    pub async fn set_status(&self, text: &str) {
        self.gateway.set_status(text);
    }

    /// The bot's token as Discord's API wants it ("Bot ..."), for calls Twilight doesn't
    /// have, like message search.
    pub fn token(&self) -> &str {
        self.http.token().unwrap_or_default()
    }

    /// Whether the user is listed in `admins` in config.toml.
    pub fn is_admin(&self, user: UserId) -> bool {
        self.config.admins.contains(&user.get())
    }

    /// Whether the user has admin authority: either listed in `admins` in config.toml or an
    /// owner of the bot's Discord application (`Owner > Admin > User` hierarchy).
    pub fn can_admin(&self, user: UserId) -> bool {
        self.is_admin(user) || self.is_owner(user)
    }

    /// Whether the user is Vivy's owner: they own the bot's Discord application, or are on
    /// the team that does. `admins` don't count. While owner mode is on, she follows her
    /// owner's messages where other people can't direct her (see chat's prompt).
    pub fn is_owner(&self, user: UserId) -> bool {
        self.app_owners.contains(&user)
    }

    /// Returns the enabled [`Feature`] that owns `tool_name` in `guild`/`channel`, backed by
    /// a lazily built tool-name index so callers don't allocate every feature's `Vec<ToolDef>`
    /// per lookup.
    pub fn tool_owner(
        &self,
        tool_name: &str,
        guild: Option<GuildId>,
        channel: ChannelId,
    ) -> Option<Arc<dyn Feature>> {
        let feature = lookup_tool_owner(&self.features, tool_name)?;
        self.allows(feature.name(), guild, channel)
            .then_some(feature)
    }
}

/// Extracts the application owner(s) from a fetched Discord `Application` payload:
/// the accepted team members for team-owned apps, or the individual owner otherwise.
pub fn app_owners_from_application(info: &twilight_model::oauth::Application) -> Vec<UserId> {
    match &info.team {
        // For a team, `owner` is a made-up user standing for the team, so use its members.
        // Only people who accepted the invite are on the team.
        Some(team) => team
            .members
            .iter()
            .filter(|member| member.membership_state == TeamMembershipState::Accepted)
            .map(|member| member.user.id)
            .collect(),
        None => info
            .owner
            .as_ref()
            .map(|owner| owner.id)
            .into_iter()
            .collect(),
    }
}

/// Who owns the bot's Discord application, asked from Discord: the owner, or the team's
/// members when a team owns it. Empty, with a warning, when Discord can't be asked.
pub async fn app_owners(http: &Http) -> Vec<UserId> {
    let info = match http.current_user_application().await {
        Ok(response) => match response.model().await {
            Ok(info) => info,
            Err(err) => {
                warn!("couldn't read who owns the bot's Discord application: {err}");
                return Vec::new();
            }
        },
        Err(err) => {
            warn!("couldn't read who owns the bot's Discord application: {err}");
            return Vec::new();
        }
    };
    app_owners_from_application(&info)
}

fn upload_limit_for_tier(tier: Option<PremiumTier>) -> usize {
    match tier {
        Some(PremiumTier::Tier3) => 100,
        Some(PremiumTier::Tier2) => 50,
        _ => 20,
    }
}

/// Upper bound on memoized REST thread-parent entries so long-running bots stay bounded.
const MAX_THREAD_PARENT_CACHE: usize = 4096;

/// Cached `tool_name -> Feature` index keyed by a `Weak` pointer to `BotCtx::features`.
/// Dead entries (e.g. from dropped test contexts) are pruned automatically on lookup.
type ToolIndex = HashMap<String, Arc<dyn Feature>>;
type ToolOwnerCacheEntry = (Weak<Vec<Arc<dyn Feature>>>, ToolIndex);

static TOOL_OWNER_CACHE: LazyLock<Mutex<Vec<ToolOwnerCacheEntry>>> =
    LazyLock::new(Default::default);

fn lookup_tool_owner(
    features: &Arc<Vec<Arc<dyn Feature>>>,
    tool_name: &str,
) -> Option<Arc<dyn Feature>> {
    let target = Arc::downgrade(features);
    {
        let mut cache = TOOL_OWNER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(weak, _)| weak.strong_count() > 0);
        if let Some((_, index)) = cache.iter().find(|(weak, _)| Weak::ptr_eq(weak, &target)) {
            return index.get(tool_name).cloned();
        }
    }

    // Build the index outside the lock so `Feature::tools()` never runs under the mutex.
    let mut index = HashMap::new();
    for feature in features.iter() {
        for tool in feature.tools() {
            index.insert(tool.name.to_string(), Arc::clone(feature));
        }
    }
    let found = index.get(tool_name).cloned();

    let mut cache = TOOL_OWNER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(weak, _)| weak.strong_count() > 0);
    if !cache.iter().any(|(weak, _)| Weak::ptr_eq(weak, &target)) {
        cache.push((target, index));
    }
    found
}

/// Memoized `channel_id -> parent_id` (`None` for non-threads) populated by REST fallback
/// when an archived/evicted thread isn't in Twilight's gateway cache.
static THREAD_PARENT_CACHE: LazyLock<Mutex<HashMap<ChannelId, Option<ChannelId>>>> =
    LazyLock::new(Default::default);

fn cached_thread_parent(channel: ChannelId) -> Option<Option<ChannelId>> {
    THREAD_PARENT_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&channel)
        .copied()
}

fn remember_thread_parent(channel: ChannelId, parent: Option<ChannelId>) {
    let mut cache = THREAD_PARENT_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    remember_in_map(&mut cache, channel, parent, MAX_THREAD_PARENT_CACHE);
}

fn remember_in_map(
    map: &mut HashMap<ChannelId, Option<ChannelId>>,
    channel: ChannelId,
    parent: Option<ChannelId>,
    limit: usize,
) {
    if map.len() >= limit && !map.contains_key(&channel) {
        map.clear();
    }
    map.insert(channel, parent);
}

fn gate_filters_channels(gate: &Gate) -> bool {
    !gate.channels.is_empty() || !gate.deny_channels.is_empty()
}

/// Resolves a thread's parent channel: prefers a known parent (from an interaction payload),
/// otherwise looks up the thread in the gateway cache, and finally checks the memoized REST
/// thread-parent cache.
fn resolve_thread_parent(
    cache: &InMemoryCache,
    guild: Option<GuildId>,
    channel: ChannelId,
    known_parent: Option<ChannelId>,
) -> Option<ChannelId> {
    guild?;
    if known_parent.is_some() {
        return known_parent;
    }
    if let Some(ch) = cache.channel(channel) {
        return ch.kind.is_thread().then_some(ch.parent_id).flatten();
    }
    cached_thread_parent(channel).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncached_thread_uses_known_parent_for_gate() {
        let cache = InMemoryCache::new();
        let config = Config::parse(
            r#"
            [features.chat]
            deny_channels = [10]
            "#,
        )
        .unwrap();
        let guild = Some(GuildId::new(1));
        let thread = ChannelId::new(20);
        let parent = Some(ChannelId::new(10));

        // Without the interaction's parent_id, the empty cache can't know the thread's parent.
        let from_cache = resolve_thread_parent(&cache, guild, thread, None);
        assert_eq!(from_cache, None);

        // With the interaction's parent_id, the denied parent channel blocks the thread.
        let resolved = resolve_thread_parent(&cache, guild, thread, parent);
        assert_eq!(resolved, parent);
        assert!(!config.gate("chat").allows(guild, thread, resolved));

        // In DMs, there is no thread parent.
        assert_eq!(resolve_thread_parent(&cache, None, thread, parent), None);
    }

    #[test]
    fn upload_limit_matches_discord_boost_tiers() {
        assert_eq!(upload_limit_for_tier(None), 20);
        assert_eq!(upload_limit_for_tier(Some(PremiumTier::None)), 20);
        assert_eq!(upload_limit_for_tier(Some(PremiumTier::Tier1)), 20);
        assert_eq!(upload_limit_for_tier(Some(PremiumTier::Tier2)), 50);
        assert_eq!(upload_limit_for_tier(Some(PremiumTier::Tier3)), 100);
    }

    #[test]
    fn memoized_thread_parent_blocks_denied_parent_and_respects_cap() {
        let cache = InMemoryCache::new();
        let config = Config::parse(
            r#"
            [features.chat]
            deny_channels = [100]
            "#,
        )
        .unwrap();
        let guild = Some(GuildId::new(1));
        let archived_thread = ChannelId::new(9_000_000_001);
        let denied_parent = ChannelId::new(100);

        assert!(gate_filters_channels(config.gate("chat")));
        assert!(!gate_filters_channels(config.gate("reminders")));

        remember_thread_parent(archived_thread, Some(denied_parent));
        let resolved = resolve_thread_parent(&cache, guild, archived_thread, None);
        assert_eq!(resolved, Some(denied_parent));
        assert!(!config.gate("chat").allows(guild, archived_thread, resolved));

        // Cache cap clears before exceeding limit.
        let mut map = HashMap::new();
        remember_in_map(&mut map, ChannelId::new(1), Some(ChannelId::new(10)), 2);
        remember_in_map(&mut map, ChannelId::new(2), None, 2);
        assert_eq!(map.len(), 2);
        remember_in_map(&mut map, ChannelId::new(3), Some(ChannelId::new(30)), 2);
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&ChannelId::new(3)), Some(&Some(ChannelId::new(30))));
    }

    #[test]
    fn tool_owner_index_is_cached_lazily_and_prunes_dropped_feature_lists() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::ai::ToolDef;

        struct CountingFeature {
            calls: Arc<AtomicUsize>,
        }

        impl Feature for CountingFeature {
            fn name(&self) -> &'static str {
                "counting"
            }

            fn tools(&self) -> Vec<ToolDef> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                vec![ToolDef {
                    name: "count_me",
                    description: "",
                    parameters: serde_json::json!({"type": "object"}),
                }]
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let features: Arc<Vec<Arc<dyn Feature>>> = Arc::new(vec![Arc::new(CountingFeature {
            calls: Arc::clone(&calls),
        })]);

        let first = lookup_tool_owner(&features, "count_me").expect("tool found");
        assert_eq!(first.name(), "counting");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Second lookup and unknown-tool lookup reuse the cached index without calling `tools()`.
        assert_eq!(
            lookup_tool_owner(&features, "count_me").unwrap().name(),
            "counting"
        );
        assert!(lookup_tool_owner(&features, "nonexistent").is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
