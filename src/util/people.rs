//! Finding people by mention, user ID or name, and downloading their profile pictures.
//! Chat's `look_at_profile_picture` shows a picture to the model; drawing draws from them.
//!
//! In a server it uses the person's picture for that server when they have one, otherwise
//! their main one. Her own server picture is the face the mood check picked, so "me" shows
//! her as she looks right now.

use twilight_cache_inmemory::InMemoryCache;
use twilight_model::user::User;
use twilight_model::util::{ImageHash, Timestamp};

use crate::core::{Result, user_error};
use crate::util::discord::{
    GuildId, Http, Member, RoleId, UserId, avatar_url, display_name, get_member, get_user,
    member_avatar_url, member_display_name, member_name,
};
use crate::util::media::{ModelImage, download, png_link};

/// Profile pictures are small; anything bigger than this isn't one.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// Someone's profile picture, downloaded.
pub struct ProfilePicture {
    pub user: UserId,
    /// Their name where the picture was looked up.
    pub name: String,
    /// Whether it's their picture for this server rather than their main one.
    pub for_server: bool,
    pub image: ModelImage,
}

/// Where a profile picture is looked up: who asked, where, and who the bot is.
pub struct Lookup {
    pub bot: UserId,
    pub guild: Option<GuildId>,
    pub asker: UserId,
}

/// Resolved guild member data (from gateway `InMemoryCache` or Discord REST fallback).
#[derive(Debug, Clone)]
pub struct ResolvedMember {
    pub user: User,
    pub nick: Option<String>,
    pub avatar: Option<ImageHash>,
    pub roles: Vec<RoleId>,
    pub joined_at: Option<Timestamp>,
}

impl From<Member> for ResolvedMember {
    fn from(member: Member) -> Self {
        Self {
            user: member.user,
            nick: member.nick,
            avatar: member.avatar,
            roles: member.roles,
            joined_at: member.joined_at,
        }
    }
}

fn cached_member(cache: &InMemoryCache, guild: GuildId, user_id: UserId) -> Option<ResolvedMember> {
    let member = cache.member(guild, user_id)?;
    let user = cache.user(user_id)?;
    Some(ResolvedMember {
        user: user.clone(),
        nick: member.nick().map(str::to_string),
        avatar: member.avatar(),
        roles: member.roles().to_vec(),
        joined_at: member.joined_at(),
    })
}

fn cached_member_by_name(
    cache: &InMemoryCache,
    guild: GuildId,
    query: &str,
) -> Option<ResolvedMember> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let member_ids = cache.guild_members(guild)?;
    let mut prefix_match: Option<UserId> = None;
    for &uid in member_ids.iter() {
        let Some(member) = cache.member(guild, uid) else {
            continue;
        };
        let Some(user) = cache.user(uid) else {
            continue;
        };
        let nick_lower = member.nick().map(str::to_lowercase);
        let global_lower = user.global_name.as_deref().map(str::to_lowercase);
        let name_lower = user.name.to_lowercase();
        let exact = nick_lower.as_deref() == Some(needle.as_str())
            || global_lower.as_deref() == Some(needle.as_str())
            || name_lower == needle;
        if exact {
            return Some(ResolvedMember {
                user: user.clone(),
                nick: member.nick().map(str::to_string),
                avatar: member.avatar(),
                roles: member.roles().to_vec(),
                joined_at: member.joined_at(),
            });
        }
        if prefix_match.is_none()
            && (nick_lower.is_some_and(|n| n.starts_with(&needle))
                || global_lower.is_some_and(|g| g.starts_with(&needle))
                || name_lower.starts_with(&needle))
        {
            prefix_match = Some(uid);
        }
    }
    prefix_match.and_then(|uid| cached_member(cache, guild, uid))
}

/// Cache-first version of [`profile_picture`]: checks `cache` (`cache.member` + `cache.user`
/// and cached guild member names) before falling back to Discord REST.
pub async fn profile_picture_cached(
    cache: &InMemoryCache,
    http: &Http,
    lookup: &Lookup,
    query: Option<&str>,
    size: u32,
) -> Result<ProfilePicture> {
    let query = query.map(str::trim).filter(|s| !s.is_empty());
    let query = match query {
        Some(word) if is_herself(word) => Some(lookup.bot.to_string()),
        other => other.map(str::to_string),
    };

    let (user, name, url, for_server) = match lookup.guild {
        Some(guild) => {
            let member = match &query {
                None => match cached_member(cache, guild, lookup.asker) {
                    Some(m) => m,
                    None => ResolvedMember::from(get_member(http, guild, lookup.asker).await?),
                },
                Some(query) => find_member_cached(cache, http, guild, query).await?,
            };
            let (url, for_server) = match member_avatar_url(guild, member.user.id, member.avatar) {
                Some(url) => (url, true),
                None => (avatar_url(&member.user), false),
            };
            (
                member.user.id,
                member_name(member.nick.as_deref(), &member.user).to_string(),
                url,
                for_server,
            )
        }
        None => {
            let id = match &query {
                None => lookup.asker,
                Some(query) => parse_user_id(query).ok_or_else(|| {
                    user_error("In a DM I can only find people by mention or user ID.")
                })?,
            };
            if let Some(cached) = cache.user(id) {
                (
                    cached.id,
                    display_name(&cached).to_string(),
                    avatar_url(&cached),
                    false,
                )
            } else {
                let user = get_user(http, id)
                    .await
                    .map_err(|_| user_error(format!("There's nobody with ID {id}.")))?;
                (
                    user.id,
                    display_name(&user).to_string(),
                    avatar_url(&user),
                    false,
                )
            }
        }
    };

    let data = download(&png_link(&url, size), MAX_BYTES).await?;
    Ok(ProfilePicture {
        user,
        name,
        for_server,
        image: ModelImage::new("image/png", data),
    })
}

/// Cache-first version of [`find_member`]: resolves mentions, user IDs, and matching cached
/// member names from `cache` before falling back to Discord REST.
pub async fn find_member_cached(
    cache: &InMemoryCache,
    http: &Http,
    guild: GuildId,
    query: &str,
) -> Result<ResolvedMember> {
    match parse_user_id(query) {
        Some(id) => {
            if let Some(cached) = cached_member(cache, guild, id) {
                return Ok(cached);
            }
            get_member(http, guild, id)
                .await
                .map(ResolvedMember::from)
                .map_err(|_| user_error(format!("Nobody with ID {id} is in this server.")))
        }
        None => {
            if let Some(cached) = cached_member_by_name(cache, guild, query) {
                return Ok(cached);
            }
            find_member(http, guild, query)
                .await
                .map(ResolvedMember::from)
        }
    }
}
/// The profile picture of the person `query` names (a mention, user ID, name, or `me` for
/// the bot), or the asker's without one. Discord makes it `size` pixels wide, as a PNG.
pub async fn profile_picture(
    http: &Http,
    lookup: &Lookup,
    query: Option<&str>,
    size: u32,
) -> Result<ProfilePicture> {
    let query = query.map(str::trim).filter(|s| !s.is_empty());
    let query = match query {
        Some(word) if is_herself(word) => Some(lookup.bot.to_string()),
        other => other.map(str::to_string),
    };

    // (who it is, their name, the picture's link, whether it's their picture for this server)
    let (user, name, url, for_server) = match lookup.guild {
        Some(guild) => {
            let member = match &query {
                None => get_member(http, guild, lookup.asker).await?,
                Some(query) => find_member(http, guild, query).await?,
            };
            let (url, for_server) = match member_avatar_url(guild, member.user.id, member.avatar) {
                Some(url) => (url, true),
                None => (avatar_url(&member.user), false),
            };
            (
                member.user.id,
                member_display_name(&member).to_string(),
                url,
                for_server,
            )
        }
        // A DM has no member list to search by name.
        None => {
            let id = match &query {
                None => lookup.asker,
                Some(query) => parse_user_id(query).ok_or_else(|| {
                    user_error("In a DM I can only find people by mention or user ID.")
                })?,
            };
            let user = get_user(http, id)
                .await
                .map_err(|_| user_error(format!("There's nobody with ID {id}.")))?;
            (
                user.id,
                display_name(&user).to_string(),
                avatar_url(&user),
                false,
            )
        }
    };

    let data = download(&png_link(&url, size), MAX_BYTES).await?;
    Ok(ProfilePicture {
        user,
        name,
        for_server,
        image: ModelImage::new("image/png", data),
    })
}

/// The words a model might use for itself.
pub fn is_herself(query: &str) -> bool {
    matches!(
        query.to_lowercase().as_str(),
        "me" | "myself" | "you" | "yourself" | "self"
    )
}

/// A server member from a mention, user ID or name.
pub async fn find_member(http: &Http, guild: GuildId, query: &str) -> Result<Member> {
    match parse_user_id(query) {
        Some(id) => get_member(http, guild, id)
            .await
            .map_err(|_| user_error(format!("Nobody with ID {id} is in this server."))),
        None => http
            .search_guild_members(guild, query)
            .limit(5)
            .await?
            .models()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| user_error(format!("No member matches \"{query}\"."))),
    }
}

/// "<@123>", "<@!123>" or "123" → the ID.
pub fn parse_user_id(text: &str) -> Option<UserId> {
    let digits = text
        .trim_start_matches("<@")
        .trim_start_matches('!')
        .trim_end_matches('>');
    digits
        .parse::<u64>()
        .ok()
        .filter(|&id| id > 0)
        .map(UserId::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_when_she_means_herself() {
        assert!(is_herself("me"));
        assert!(is_herself("Yourself"));
        assert!(!is_herself("Cherry"));
    }

    #[test]
    fn user_ids() {
        assert_eq!(parse_user_id("<@123>"), Some(UserId::new(123)));
        assert_eq!(parse_user_id("<@!123>"), Some(UserId::new(123)));
        assert_eq!(parse_user_id("123"), Some(UserId::new(123)));
        assert_eq!(parse_user_id("cherry"), None);
    }

    #[tokio::test]
    async fn find_member_cached_hits_in_memory_cache_without_rest() {
        use twilight_gateway::Event;
        use twilight_model::gateway::payload::incoming::MemberAdd;

        let cache = InMemoryCache::new();
        let guild = GuildId::new(10);
        let user_id = UserId::new(42);
        let member: Member = serde_json::from_value(serde_json::json!({
            "user": {
                "id": "42",
                "username": "cherry",
                "discriminator": "0",
                "global_name": "Cherry Blossom"
            },
            "nick": "Cher",
            "roles": [],
            "joined_at": "2024-01-01T00:00:00.000000+00:00",
            "deaf": false,
            "mute": false,
            "flags": 0
        }))
        .unwrap();
        cache.update(&Event::MemberAdd(Box::new(MemberAdd {
            guild_id: guild,
            member,
        })));

        // Dummy HTTP client with invalid token — proves cache hit never calls REST.
        let http = Http::new("Bot invalid".into());
        let by_id = find_member_cached(&cache, &http, guild, "<@42>")
            .await
            .unwrap();
        assert_eq!(by_id.user.id, user_id);
        assert_eq!(by_id.nick.as_deref(), Some("Cher"));

        let by_nick = find_member_cached(&cache, &http, guild, "cher")
            .await
            .unwrap();
        assert_eq!(by_nick.user.id, user_id);

        let by_username = find_member_cached(&cache, &http, guild, "cherry")
            .await
            .unwrap();
        assert_eq!(by_username.user.id, user_id);
    }
}
