//! Link keys: the same post shared twice gives the same key, whichever mirror it came
//! through and whatever tracking junk it carries.
//!
//! Links to known sites count: social media, video, music, art and game stores
//! ([`link_key`]). Links to any other site count only when Discord previews them as an
//! article, like a news story ([`article_key`]); a daily game like rngdle.com is posted
//! again and again without reposting anything, and previews as a plain link.
//!
//! Known sites key on the post's id: `x:1844012345678901234`, `youtube:dQw4w9WgXcQ`.
//! Everything else keys on host + path + the query parameters that matter.
//! Pure functions, tested below.

use reqwest::Url;

/// Sites whose posts are pictures. Their link previews are hashed too, because people often
/// repost just the picture from a tweet. Other sites (video, music, articles) only get the
/// link key.
const PICTURE_SITES: &[&str] = &[
    "x",
    "bsky",
    "threads",
    "instagram",
    "reddit",
    "pixiv",
    "tumblr",
    "imgur",
    "pinterest",
];

/// Links that are never snails: GIFs from Discord's picker get reused all the time, and a
/// link to another Discord message is a reference, not a repost.
const IGNORED_SITES: &[&str] = &["gif", "discord"];

/// The only files on Discord's CDN that count: things people uploaded, except GIFs
/// ([`is_gif`]). Everything else there
/// is part of Discord itself and gets reused all the time: custom emoji and stickers sent as
/// links (how people without Nitro, or with a client mod, use another server's emoji),
/// avatars, server icons, banners.
const DISCORD_UPLOADS: &[&str] = &["attachments", "ephemeral-attachments"];

/// Embed fixers that also answer on one-letter subdomains: d.fxtwitter.com (just the media),
/// g.fxbsky.app (gallery), c.vxtwitter.com...
const MIRRORS: &[&str] = &[
    "fxtwitter.com",
    "vxtwitter.com",
    "fixupx.com",
    "fixvx.com",
    "fxbsky.app",
    "vxbsky.app",
    "ddinstagram.com",
    "kkinstagram.com",
    "uuinstagram.com",
    "vxinstagram.com",
    "instagramez.com",
    "oginstagram.com",
    "eeinstagram.com",
    "kirkstagram.com",
    "vxtiktok.com",
    "rxddit.com",
    "vxreddit.com",
    "fxreddit.seria.moe",
    "fzthreads.com",
    "phixiv.net",
    "txtumblr.com",
];

/// Which site a host belongs to. Embed-fixer mirrors count as the site they mirror.
fn site_of_host(host: &str) -> Option<&'static str> {
    // d.fxtwitter.com -> fxtwitter.com
    let host = match host.split_once('.') {
        Some((sub, rest)) if sub.len() == 1 && MIRRORS.contains(&rest) => rest,
        _ => host,
    };
    Some(match host {
        "twitter.com" | "x.com" | "fxtwitter.com" | "vxtwitter.com" | "fixupx.com"
        | "fixvx.com" | "twittpr.com" | "girlcockx.com" | "nitter.net" | "xcancel.com"
        | "nitter.poast.org" | "mobile.twitter.com" | "mobile.x.com" => "x",
        "bsky.app" | "fxbsky.app" | "vxbsky.app" | "bskx.app" | "bskyx.app" | "bsyy.app" => "bsky",
        "threads.net"
        | "threads.com"
        | "fixthreads.net"
        | "vxthreads.net"
        | "fzthreads.com"
        | "fixthreads.seria.moe"
        | "th.embeds.now" => "threads",
        "instagram.com" | "ddinstagram.com" | "instagramez.com" | "kkinstagram.com"
        | "uuinstagram.com" | "vxinstagram.com" | "kirkstagram.com" | "oginstagram.com"
        | "eeinstagram.com" => "instagram",
        "tiktok.com" | "vxtiktok.com" | "tnktok.com" | "tfxktok.com" | "tiktxk.com" => "tiktok",
        "youtube.com"
        | "music.youtube.com"
        | "youtube-nocookie.com"
        | "youtu.be"
        | "koutube.com" => "youtube",
        "reddit.com" | "old.reddit.com" | "new.reddit.com" | "np.reddit.com" | "sh.reddit.com"
        | "rxddit.com" | "vxreddit.com" | "redditez.com" | "redd.it" | "fxreddit.seria.moe"
        | "r.embeds.now" => "reddit",
        "facebook.com" | "fb.com" | "facebookez.com" => "facebook",
        "pixiv.net" | "phixiv.net" | "ppxiv.net" => "pixiv",
        "tumblr.com" | "tpmblr.com" | "txtumblr.com" => "tumblr",
        "twitch.tv" | "clips.twitch.tv" | "fxtwitch.seria.moe" => "twitch",
        "imgur.com" | "i.imgur.com" => "imgur",
        "streamable.com" => "streamable",
        "open.spotify.com" | "fxspotify.com" => "spotify",
        "soundcloud.com" => "soundcloud",
        "pinterest.com" => "pinterest",
        "discord.com" | "ptb.discord.com" | "canary.discord.com" | "discordapp.com" => "discord",
        "cdn.discordapp.com" | "media.discordapp.net" => "discord-cdn",
        _ if is_host_or_subdomain(host, "klipy.com")
            || is_host_or_subdomain(host, "tenor.com")
            || is_host_or_subdomain(host, "giphy.com")
            || is_host_or_subdomain(host, "gfycat.com")
            || is_host_or_subdomain(host, "redgifs.com") =>
        {
            "gif"
        }
        // Game stores.
        "store.steampowered.com" | "steamcommunity.com" => "steam",
        "store.epicgames.com" => "epic",
        "gog.com" => "gog",
        "store.playstation.com" => "playstation",
        "nintendo.com" => "nintendo",
        "xbox.com" => "xbox",
        "itch.io" => "itch",
        _ if host.ends_with(".tumblr.com") => "tumblr",
        _ if host.ends_with(".itch.io") => "itch",
        _ => return None,
    })
}

/// The host without `www.` or `m.`, lowercase.
fn host(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    Some(host.to_string())
}

/// The path segments, without empty ones.
fn segments(url: &Url) -> Vec<&str> {
    url.path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default()
}

/// The site a link belongs to, like `"x"`, or None for sites we don't know.
pub fn site(link: &str) -> Option<&'static str> {
    let url = Url::parse(link).ok()?;
    site_of_host(&host(&url)?)
}

/// Whether a link preview from this site is worth hashing. See [`PICTURE_SITES`].
pub fn has_pictures(link: &str) -> bool {
    site(link).is_some_and(|s| PICTURE_SITES.contains(&s))
}

/// The path segment right after `marker`: `after(.., "status")` in /user/status/123 is "123".
fn after<'a>(segs: &[&'a str], marker: &str) -> Option<&'a str> {
    let i = segs.iter().position(|s| *s == marker)?;
    segs.get(i + 1).copied()
}

/// Whether `s` is all digits, like a post id on many sites.
fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The id of a post, video or file on a known site. None when the link isn't one post
/// (a profile, a search...); it then gets the plain host + path key.
fn post_id(site: &str, host: &str, segs: &[&str], url: &Url) -> Option<String> {
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.to_string())
    };
    let first = segs.first().copied();
    let id = match site {
        "x" => after(segs, "status")?.to_string(),
        // Bluesky post ids are only unique per account, so keep the handle (case-insensitive).
        "bsky" => format!(
            "{}/{}",
            after(segs, "profile")?.to_ascii_lowercase(),
            after(segs, "post")?
        ),
        "threads" => after(segs, "post")?.to_string(),
        "instagram" => {
            let i = segs
                .iter()
                .position(|s| matches!(*s, "p" | "reel" | "reels" | "tv"))?;
            segs.get(i + 1)?.to_string()
        }
        "tiktok" => after(segs, "video").or(after(segs, "photo"))?.to_string(),
        "youtube" if host == "youtu.be" => first?.to_string(),
        "youtube" => match first {
            Some("shorts" | "live" | "embed" | "v") => segs.get(1)?.to_string(),
            _ => param("v")?,
        },
        "reddit" if host == "redd.it" => first?.to_string(),
        "reddit" => after(segs, "comments")
            .or(match segs {
                ["gallery", id, ..] => Some(*id),
                _ => None,
            })?
            .to_string(),
        "facebook" => after(segs, "posts")
            .or(after(segs, "videos"))
            .or(after(segs, "reel"))
            .map(str::to_string)
            .or_else(|| param("v"))
            .or_else(|| param("story_fbid"))?,
        "pixiv" => after(segs, "artworks")?.to_string(),
        // <blog>.tumblr.com/post/<id> or tumblr.com/<blog>/<id>. Post ids are global numbers.
        // Anything else (tumblr.com/tagged/cats, the media CDN...) isn't one post.
        "tumblr" => {
            let id = if matches!(host, "tumblr.com" | "tpmblr.com" | "txtumblr.com") {
                segs.get(1).copied()
            } else {
                after(segs, "post")
            };
            id.filter(|id| is_number(id))?.to_string()
        }
        // clips.twitch.tv/<slug>, or clips.twitch.tv/embed?clip=<slug> in a player.
        "twitch" if host == "clips.twitch.tv" => match first? {
            "embed" => format!("clip/{}", param("clip")?),
            slug => format!("clip/{slug}"),
        },
        "twitch" => match (after(segs, "clip"), after(segs, "videos")) {
            (Some(clip), _) => format!("clip/{clip}"),
            (None, Some(video)) => format!("video/{video}"),
            _ if host == "fxtwitch.seria.moe" && segs.len() == 1 => format!("clip/{}", segs[0]),
            _ => return None,
        },
        // i.imgur.com/<id>.jpg and imgur.com/<id> are the same picture. Longer paths
        // (imgur.com/t/<tag>, imgur.com/user/<name>...) aren't one picture.
        "imgur" => match segs {
            ["a" | "gallery", id, ..] => format!("album/{id}"),
            [file] => file.split('.').next()?.to_string(),
            _ => return None,
        },
        // streamable.com/<id>, or streamable.com/e/<id> in a player.
        "streamable" => match segs {
            [id] | ["e", id] => id.to_string(),
            _ => return None,
        },
        // open.spotify.com/track/<id>, also with /intl-de/ or /embed/ in front, and old
        // playlist links: /user/<name>/playlist/<id>.
        "spotify" => {
            let s: Vec<&str> = segs
                .iter()
                .copied()
                .filter(|s| !s.starts_with("intl-") && *s != "embed")
                .collect();
            match s.as_slice() {
                [
                    kind @ ("track" | "album" | "playlist" | "artist" | "episode" | "show"),
                    id,
                ] => {
                    format!("{kind}/{id}")
                }
                ["user", _, "playlist", id] => format!("playlist/{id}"),
                _ => return None,
            }
        }
        "pinterest" => after(segs, "pin")?.to_string(),
        // store.steampowered.com/app/<id>/<name>/ and steamcommunity.com/app/<id>, and
        // workshop items: steamcommunity.com/sharedfiles/filedetails/?id=<id>.
        "steam" if segs.first() == Some(&"sharedfiles") => format!("file/{}", param("id")?),
        "steam" => format!("app/{}", after(segs, "app")?),
        // The stores put the language in the path (/en-US/, /de/), so key on what follows.
        "epic" => after(segs, "p")?.to_string(),
        "gog" => after(segs, "game")?.to_string(),
        "playstation" => match (after(segs, "product"), after(segs, "concept")) {
            (Some(id), _) => format!("product/{id}"),
            (_, Some(id)) => format!("concept/{id}"),
            _ => return None,
        },
        "nintendo" => after(segs, "products")?.to_string(),
        // xbox.com/en-US/games/store/<name>/<id>: the id stays when the name changes.
        "xbox" => {
            let i = segs.iter().position(|s| *s == "store")?;
            segs.get(i + 2)?.to_string()
        }
        // <dev>.itch.io/<game>. itch.io itself is the store's own pages.
        "itch" if host != "itch.io" => {
            let dev = host.strip_suffix(".itch.io")?;
            format!("{dev}/{}", first?)
        }
        // The same file from either host; the query is a signature that changes daily.
        "discord-cdn" => segs.join("/"),
        _ => return None,
    };
    Some(format!("{site}:{id}"))
}

/// Query parameters that are tracking on every site. Parameters starting with `utm_` too.
const JUNK_PARAMS: &[&str] = &["fbclid", "gclid", "igsh", "igshid", "mibextid", "ref_src"];

/// Query parameters that are junk only on some sites. Elsewhere a short name like `t` can
/// matter, so each site lists its own.
fn site_junk(site: &str) -> &'static [&'static str] {
    match site {
        "x" => &["s", "t"],
        "youtube" => &["si", "feature", "pp", "t"],
        "spotify" => &["si", "context"],
        "reddit" => &["rdt", "share_id", "context", "ref", "ref_source"],
        "threads" => &["xmt"],
        "tiktok" => &["is_from_webapp", "sender_device", "web_id", "_r", "_t"],
        "steam" => &["snr", "curator_clanid"],
        _ => &[],
    }
}

/// Whether links of this site (with these path segments) never count. See [`IGNORED_SITES`]
/// and [`DISCORD_UPLOADS`].
fn is_ignored_site(site: Option<&str>, segs: &[&str]) -> bool {
    match site {
        Some("discord-cdn") => {
            !segs.first().is_some_and(|s| DISCORD_UPLOADS.contains(s))
                || segs.last().is_some_and(|file| is_gif(file))
        }
        Some(site) => IGNORED_SITES.contains(&site),
        None => false,
    }
}

/// Whether a file name is a GIF. GIFs saved on Discord are reaction pictures, reused like the
/// ones from the GIF picker, so they never count.
pub fn is_gif(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.ends_with(".gif") || lower.ends_with(".gifv")
}

/// Whether a media URL points to a GIF or a known GIF-transcoder endpoint (such as
/// `gif.fxtwitter.com`, `gifconvert.vxtwitter.com`, `video.twimg.com/tweet_video/`, or
/// `*.giphy.com` / `*.tenor.com` / `*.klipy.com`). Strips query strings before checking
/// file extensions so signed CDN URLs (`.../funny.gif?width=200`) are caught too.
pub fn is_gif_url(link: &str) -> bool {
    let Ok(url) = Url::parse(link) else {
        return is_gif(link);
    };
    if is_gif(url.path()) {
        return true;
    }
    let Some(h) = host(&url) else {
        return false;
    };
    if site_of_host(&h) == Some("gif") {
        return true;
    }
    if matches!(h.as_str(), "gif.fxtwitter.com" | "gifconvert.vxtwitter.com") {
        return true;
    }
    h == "video.twimg.com" && url.path().starts_with("/tweet_video/")
}

/// Whether a link never counts as a snail, like a custom emoji or a GIF from Discord's
/// picker. Its preview isn't hashed either.
pub fn is_ignored(link: &str) -> bool {
    if is_gif_url(link) {
        return true;
    }
    let Ok(url) = Url::parse(link) else {
        return false;
    };
    host(&url).is_some_and(|host| is_ignored_site(site_of_host(&host), &segments(&url)))
}

/// Whether a host is a daily-game domain (e.g. `rngdle.com`, `loldle.net`, `krillion.io`,
/// `minellion.io`) whose share links are posted repeatedly every day and are never reposts.
fn is_daily_game_host(host: &str) -> bool {
    if matches!(host, "krillion.io" | "minellion.io") {
        return true;
    }
    // Many daily Wordle-like games use a `<something>dle.<tld>` domain (rngdle.com,
    // loldle.net, pokedle.net, moviedle.app, worldle.teuteuf.fr, etc.).
    host.split('.')
        .any(|label| label.len() > 3 && label.ends_with("dle"))
}

/// Whether a URL on an unknown site looks like a specific article/post rather than a
/// homepage or generic single-word hub/lobby page (like `krillion.io/friends`).
fn looks_like_article_path(segs: &[&str], has_query: bool) -> bool {
    if has_query {
        return true;
    }
    match segs {
        [] => false,
        [only] => only.contains('-') || only.contains('_') || only.len() >= 16,
        _ => true,
    }
}

/// The key a link is stored under, or None when it isn't a web link, isn't on a site we
/// know (see the top of this file), or should never count as a snail (see [`IGNORED_SITES`]).
pub fn link_key(link: &str) -> Option<String> {
    let url = Url::parse(link).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = host(&url)?;
    let segs = segments(&url);
    let site = site_of_host(&host);
    if is_ignored_site(site, &segs) {
        return None;
    }
    // Other sites only count as articles (see article_key). Pictures from them are still
    // compared by their fingerprint (see collect.rs), so a reposted picture is caught either
    // way.
    let site = site?;
    if let Some(key) = post_id(site, &host, &segs, &url) {
        return Some(key);
    }
    let key = plain_key(&url, &host, &segs, site_junk(site));
    // A bare homepage of a root site (`https://tiktok.com/`, `https://youtube.com/`) or
    // recurring storefront hub (`store.epicgames.com/*/free-games`) is not a specific post.
    if segs.is_empty()
        && key.ends_with('/')
        && !host.ends_with(".tumblr.com")
        && !host.ends_with(".itch.io")
    {
        return None;
    }
    if site == "epic" && segs.last() == Some(&"free-games") {
        return None;
    }
    Some(key)
}

/// The key of an article on a site we don't know, like a news story: host + path + the
/// query parameters that matter. Only for links Discord previewed as an article; see
/// `collect::article_links`. None for known sites, which [`link_key`] keys, None for daily
/// game domains, and None for bare homepages or generic single-word hub paths.
pub fn article_key(link: &str) -> Option<String> {
    let url = Url::parse(link).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = host(&url)?;
    if site_of_host(&host).is_some() || is_daily_game_host(&host) {
        return None;
    }
    let segs = segments(&url);
    let key = plain_key(&url, &host, &segs, &[]);
    let has_query = key.contains('?');
    if !looks_like_article_path(&segs, has_query) {
        return None;
    }
    Some(key)
}

/// Whether a key saved before #156 would still be made: a known site's key. Keys of other
/// sites were saved for every link then, daily games too, so they are dropped once.
pub fn is_known_site_key(key: &str) -> bool {
    // Post ids look like `x:123`; hosts never hold a `:` (ports aren't kept).
    if let Some((site, id)) = key.split_once(':')
        && !site.is_empty()
        && site.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        let segs: Vec<&str> = id.split('/').collect();
        return !is_ignored_site(Some(site), &segs);
    }
    let (host, path) = key.split_once('/').unwrap_or((key, ""));
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let site = site_of_host(host);
    site.is_some() && !is_ignored_site(site, &segs)
}

/// host/path?query, with the query sorted and tracking junk (and `junk`) dropped.
fn plain_key(url: &Url, host: &str, segs: &[&str], junk: &[&str]) -> String {
    let mut params: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| {
            !JUNK_PARAMS.contains(&k.as_ref())
                && !junk.contains(&k.as_ref())
                && !k.starts_with("utm_")
        })
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    params.sort();
    let mut key = format!("{host}/{}", segs.join("/"));
    for (i, (k, v)) in params.iter().enumerate() {
        key.push(if i == 0 { '?' } else { '&' });
        key.push_str(&format!("{k}={v}"));
    }
    key
}

/// Whether `host` is `domain` itself or a subdomain of it (`old.reddit.com`, not
/// `notreddit.com`).
fn is_host_or_subdomain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Short links that hide the post id. Following the redirect gives the full link, which is
/// far cheaper than downloading and hashing a picture.
pub fn needs_resolving(link: &str) -> bool {
    let Ok(url) = Url::parse(link) else {
        return false;
    };
    let Some(host) = host(&url) else {
        return false;
    };
    let segs = segments(&url);
    matches!(
        host.as_str(),
        "vm.tiktok.com"
            | "vt.tiktok.com"
            | "vm.vxtiktok.com"
            | "vt.vxtiktok.com"
            | "tt.site"
            | "pin.it"
            | "fb.watch"
            | "t.co"
            | "bit.ly"
            | "on.soundcloud.com"
            | "spotify.link"
    ) || ((host == "tiktok.com" || is_host_or_subdomain(&host, "vxtiktok.com"))
        && segs.first() == Some(&"t"))
        || ((is_host_or_subdomain(&host, "reddit.com")
            || is_host_or_subdomain(&host, "rxddit.com")
            || is_host_or_subdomain(&host, "vxreddit.com")
            || is_host_or_subdomain(&host, "fxreddit.seria.moe")
            || host == "r.embeds.now")
            && segs.get(2) == Some(&"s"))
        || (host == "facebook.com" && segs.first() == Some(&"share"))
        || ((host == "instagram.com"
            || is_host_or_subdomain(&host, "ddinstagram.com")
            || is_host_or_subdomain(&host, "oginstagram.com")
            || is_host_or_subdomain(&host, "eeinstagram.com")
            || is_host_or_subdomain(&host, "kirkstagram.com"))
            && segs.first() == Some(&"share"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &str, b: &str) -> bool {
        link_key(a).unwrap() == link_key(b).unwrap()
    }

    #[test]
    fn mirrors_share_a_key() {
        let pairs = [
            (
                "https://x.com/user/status/1844012345678901234",
                "https://fxtwitter.com/user/status/1844012345678901234/photo/1",
            ),
            (
                "https://twitter.com/user/status/1844012345678901234?s=20",
                "https://vxtwitter.com/other/status/1844012345678901234",
            ),
            (
                "https://fixupx.com/a/status/1844012345678901234",
                "https://xcancel.com/a/status/1844012345678901234",
            ),
            (
                "https://girlcockx.com/a/status/1844012345678901234",
                "https://x.com/a/status/1844012345678901234",
            ),
            (
                "https://bsky.app/profile/cherry.bsky.social/post/3l5abcxyz",
                "https://fxbsky.app/profile/cherry.bsky.social/post/3l5abcxyz",
            ),
            (
                "https://www.threads.net/@user/post/C9xYz12AbCd",
                "https://www.threads.com/@user/post/C9xYz12AbCd?xmt=abc",
            ),
            (
                "https://www.instagram.com/reel/C1a2B3c4D5e/?igsh=xyz",
                "https://ddinstagram.com/reel/C1a2B3c4D5e/",
            ),
            (
                "https://www.instagram.com/p/C1a2B3c4D5e/",
                "https://kkinstagram.com/reels/C1a2B3c4D5e",
            ),
            (
                "https://kirkstagram.com/p/C1a2B3c4D5e/",
                "https://www.instagram.com/p/C1a2B3c4D5e/",
            ),
            (
                "https://oginstagram.com/reel/C1a2B3c4D5e/",
                "https://eeinstagram.com/p/C1a2B3c4D5e/",
            ),
            (
                "https://fzthreads.com/@user/post/C9xYz12AbCd",
                "https://www.threads.net/@user/post/C9xYz12AbCd",
            ),
            (
                "https://fixthreads.seria.moe/@user/post/C9xYz12AbCd",
                "https://th.embeds.now/@user/post/C9xYz12AbCd",
            ),
            (
                "https://fxreddit.seria.moe/r/memes/comments/1abcde/title/",
                "https://r.embeds.now/r/memes/comments/1abcde/",
            ),
            (
                "https://txtumblr.com/someblog/7012345678",
                "https://www.tumblr.com/someblog/7012345678",
            ),
            (
                "https://fxtwitch.seria.moe/FunnyClipSlug-abc",
                "https://clips.twitch.tv/FunnyClipSlug-abc",
            ),
            (
                "https://koutube.com/watch?v=dQw4w9WgXcQ",
                "https://youtu.be/dQw4w9WgXcQ",
            ),
            (
                "https://fxspotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
                "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
            ),
            (
                "https://www.tiktok.com/@user/video/7412345678901234567?is_from_webapp=1",
                "https://vxtiktok.com/@user/video/7412345678901234567",
            ),
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
                "https://youtu.be/dQw4w9WgXcQ?si=abc",
            ),
            (
                "https://youtube.com/shorts/abcdEFGhijk",
                "https://m.youtube.com/watch?v=abcdEFGhijk&feature=share",
            ),
            (
                "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
                "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            ),
            (
                "https://www.reddit.com/r/memes/comments/1abcde/funny_title/",
                "https://old.reddit.com/r/memes/comments/1abcde/",
            ),
            (
                "https://redd.it/1abcde",
                "https://rxddit.com/r/memes/comments/1abcde/x",
            ),
            (
                "https://www.facebook.com/user/posts/123456789?mibextid=abc",
                "https://m.facebook.com/user/posts/123456789",
            ),
            (
                "https://www.facebook.com/watch/?v=987654321",
                "https://www.facebook.com/user/videos/987654321/",
            ),
            (
                "https://www.pixiv.net/en/artworks/12345678",
                "https://phixiv.net/artworks/12345678",
            ),
            (
                "https://someblog.tumblr.com/post/7012345678/title-here",
                "https://www.tumblr.com/someblog/7012345678",
            ),
            (
                "https://clips.twitch.tv/FunnyClipSlug-abc",
                "https://www.twitch.tv/streamer/clip/FunnyClipSlug-abc?filter=clips",
            ),
            (
                "https://i.imgur.com/AbCdEf1.jpeg",
                "https://imgur.com/AbCdEf1",
            ),
            (
                "https://streamable.com/abc123",
                "https://streamable.com/abc123?src=player",
            ),
            (
                "https://open.spotify.com/intl-de/track/4uLU6hMCjMI75M1A2tKUQC?si=x",
                "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
            ),
            (
                "https://www.pinterest.com/pin/1234567890/",
                "https://pinterest.com/pin/1234567890",
            ),
            (
                "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=a&is=b&hm=c",
                "https://media.discordapp.net/attachments/1/2/cat.png?ex=d&is=e&hm=f&width=400",
            ),
            (
                "https://www.youtube.com/@channel?utm_source=discord",
                "https://www.youtube.com/@channel?fbclid=abc",
            ),
            (
                "https://www.reddit.com/r/memes/?gclid=def",
                "https://www.reddit.com/r/memes/",
            ),
            (
                "https://www.youtube.com/@channel?si=abc",
                "https://www.youtube.com/@channel",
            ),
            ("https://x.com/user?s=20&t=abc", "https://x.com/user"),
            (
                "https://d.fxtwitter.com/a/status/1844012345678901234",
                "https://x.com/a/status/1844012345678901234",
            ),
            (
                "https://c.vxtwitter.com/a/status/1844012345678901234",
                "https://i.fxtwitter.com/a/status/1844012345678901234",
            ),
            (
                "https://g.fxbsky.app/profile/cherry.bsky.social/post/3l5abcxyz",
                "https://bsky.app/profile/cherry.bsky.social/post/3l5abcxyz",
            ),
            (
                "https://d.ddinstagram.com/p/C1a2B3c4D5e/",
                "https://www.instagram.com/p/C1a2B3c4D5e/",
            ),
            (
                "https://clips.twitch.tv/embed?clip=FunnyClipSlug-abc&parent=example.com",
                "https://clips.twitch.tv/FunnyClipSlug-abc",
            ),
            (
                "https://streamable.com/e/abc123",
                "https://streamable.com/abc123",
            ),
            (
                "https://open.spotify.com/embed/track/4uLU6hMCjMI75M1A2tKUQC",
                "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
            ),
            (
                "https://open.spotify.com/user/someone/playlist/37i9dQZF1DXcBWIGoYBM5M",
                "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
            ),
            // Game stores, whatever the language or the name in the link.
            (
                "https://store.steampowered.com/app/1145360/Hades/?snr=1_7_7_151_150_1",
                "https://steamcommunity.com/app/1145360",
            ),
            (
                "https://steamcommunity.com/sharedfiles/filedetails/?id=123456",
                "https://steamcommunity.com/sharedfiles/filedetails?id=123456&searchtext=",
            ),
            (
                "https://store.epicgames.com/en-US/p/hades",
                "https://store.epicgames.com/de/p/hades",
            ),
            (
                "https://www.gog.com/en/game/hades",
                "https://www.gog.com/game/hades",
            ),
            (
                "https://store.playstation.com/en-us/concept/10001234",
                "https://store.playstation.com/de-de/concept/10001234",
            ),
            (
                "https://www.nintendo.com/us/store/products/hades-switch/",
                "https://www.nintendo.com/en-gb/store/products/hades-switch",
            ),
            (
                "https://www.xbox.com/en-US/games/store/hades/9P8DL6W0JBB8",
                "https://www.xbox.com/de-DE/games/store/hades-neu/9P8DL6W0JBB8",
            ),
            (
                "https://dev.itch.io/some-game",
                "https://dev.itch.io/some-game/devlog/1",
            ),
        ];
        for (a, b) in pairs {
            assert!(
                same(a, b),
                "{a} and {b} should match: {:?} {:?}",
                link_key(a),
                link_key(b)
            );
        }
    }

    #[test]
    fn different_posts_differ() {
        let pairs = [
            (
                "https://x.com/user/status/1844012345678901234",
                "https://x.com/user/status/1844012345678909999",
            ),
            (
                "https://bsky.app/profile/a.bsky.social/post/3l5abcxyz",
                "https://bsky.app/profile/b.bsky.social/post/3l5abcxyz",
            ),
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "https://www.youtube.com/watch?v=oHg5SJYRHA0",
            ),
            (
                "https://cdn.discordapp.com/attachments/1/2/cat.png",
                "https://cdn.discordapp.com/attachments/1/3/cat.png",
            ),
            // Short parameters only count as junk on the sites that use them that way.
            (
                "https://www.reddit.com/search/?q=cats&t=week",
                "https://www.reddit.com/search/?q=cats&t=all",
            ),
            (
                "https://store.steampowered.com/app/1145360/",
                "https://store.steampowered.com/app/2344520/",
            ),
            (
                "https://dev.itch.io/some-game",
                "https://other.itch.io/some-game",
            ),
            // Pages that aren't one post mustn't share a key.
            (
                "https://www.tumblr.com/tagged/cats",
                "https://www.tumblr.com/tagged/dogs",
            ),
            (
                "https://www.tumblr.com/search/cats",
                "https://www.tumblr.com/tagged/cats",
            ),
            (
                "https://64.media.tumblr.com/abc/s640x960/one.jpg",
                "https://64.media.tumblr.com/def/s640x960/two.jpg",
            ),
            (
                "https://clips.twitch.tv/embed?clip=OneClip",
                "https://clips.twitch.tv/embed?clip=OtherClip",
            ),
            ("https://imgur.com/t/cats", "https://imgur.com/t/dogs"),
            ("https://imgur.com/user/alice", "https://imgur.com/user/bob"),
            (
                "https://imgur.com/r/aww/AbCdEf1",
                "https://imgur.com/r/aww/XyZ9876",
            ),
            (
                "https://streamable.com/e/abc123",
                "https://streamable.com/e/xyz789",
            ),
            (
                "https://streamable.com/o/abc123",
                "https://streamable.com/o/xyz789",
            ),
            (
                "https://open.spotify.com/embed/track/4uLU6hMCjMI75M1A2tKUQC",
                "https://open.spotify.com/embed/track/7ouMYWpwJ422jRcDASZB7P",
            ),
            (
                "https://open.spotify.com/user/alice/playlist/37i9dQZF1DXcBWIGoYBM5M",
                "https://open.spotify.com/user/alice/playlist/37i9dQZF1DX0XUsuxWHRQd",
            ),
        ];
        for (a, b) in pairs {
            assert!(!same(a, b), "{a} and {b} should differ");
        }
    }

    #[test]
    fn ignored_links() {
        assert_eq!(link_key("https://klipy.com/gifs/dance-party-1"), None);
        assert_eq!(link_key("https://tenor.com/view/cat-12345"), None);
        assert_eq!(link_key("https://discord.com/channels/1/2/3"), None);
        assert_eq!(link_key("mailto:someone@example.com"), None);
        // Discord's own pictures, like emoji sent as links: everyone reuses them.
        for link in [
            "https://cdn.discordapp.com/emojis/1234567890.webp?size=48&name=cat&quality=lossless",
            "https://media.discordapp.net/stickers/1234567890.png?size=160",
            "https://cdn.discordapp.com/avatars/1/abc.png",
            "https://cdn.discordapp.com/icons/1/abc.png",
            "https://cdn.discordapp.com/",
        ] {
            assert_eq!(link_key(link), None, "{link}");
            assert!(is_ignored(link), "{link}");
        }
        // GIFs on Discord are reaction pictures.
        assert_eq!(
            link_key("https://cdn.discordapp.com/attachments/1/2/gato.GIF?ex=a"),
            None
        );
        // Other uploads still count.
        assert!(link_key("https://cdn.discordapp.com/attachments/1/2/cat.png").is_some());
        assert!(!is_ignored(
            "https://cdn.discordapp.com/attachments/1/2/cat.png"
        ));
        assert!(!is_ignored("https://example.com/cat.png"));
    }

    #[test]
    fn unknown_sites_only_count_as_articles() {
        // Daily games, wikis and pictures on other hosts get no link key. Pictures are still
        // compared by fingerprint.
        for link in [
            "https://rngdle.com/",
            "https://www.nytimes.com/games/wordle/index.html",
            "https://example.com/article?id=5",
            "https://en.wikipedia.org/wiki/Snail",
            "https://pbs.twimg.com/media/A.jpg?name=large",
        ] {
            assert_eq!(link_key(link), None, "{link}");
        }
        // When Discord previews one as an article, it gets an article key.
        assert_eq!(
            article_key("https://www.bbc.co.uk/news/articles/c4g0?utm_source=x&at_medium=y"),
            Some("bbc.co.uk/news/articles/c4g0?at_medium=y".to_string())
        );
        assert_eq!(
            article_key("https://example.com/article?id=5"),
            article_key("https://example.com/article?id=5&fbclid=abc")
        );
        assert_ne!(
            article_key("https://example.com/article?id=5"),
            article_key("https://example.com/article?id=6")
        );
        // Known sites already have their own key.
        assert_eq!(article_key("https://x.com/a/status/1"), None);
        assert_eq!(article_key("https://tenor.com/view/cat-1"), None);
        // Bare site homepages, daily-game domains, and generic single-word hub pages are
        // never articles (even if Discord classifies their embed as `article`).
        assert_eq!(article_key("https://rngdle.com/"), None);
        assert_eq!(article_key("https://rngdle.com/?utm_source=share"), None);
        assert_eq!(article_key("https://rngdle.com/daily/123"), None);
        assert_eq!(article_key("https://minellion.io/"), None);
        assert_eq!(article_key("https://krillion.io/friends"), None);
        assert_eq!(article_key("https://loldle.net/classic"), None);
        assert_eq!(article_key("https://example.com/play"), None);
        assert_eq!(
            article_key("https://example.com/?p=42"),
            Some("example.com/?p=42".to_string())
        );
        assert_eq!(
            article_key("https://wccftech.com/jensen-huang-financed-ai-startups"),
            Some("wccftech.com/jensen-huang-financed-ai-startups".to_string())
        );
        // Bare homepages on root known sites and Epic's free-games hub don't count.
        assert_eq!(link_key("https://tiktok.com/"), None);
        assert_eq!(link_key("https://www.youtube.com/"), None);
        assert_eq!(
            link_key("https://store.epicgames.com/en-US/free-games"),
            None
        );
        // GIF subdomains and GIF transcoder URLs are always ignored.
        for gif in [
            "https://media1.giphy.com/media/abc/giphy.gif",
            "https://c.tenor.com/abc/tenor.gif",
            "https://i.imgflip.com/b1tqux.gif",
            "https://i.imgur.com/8Z6WFQz.gif?noredirect=1",
            "https://gif.fxtwitter.com/tweet_video/HX_vbc6XAAAYkz5.webp",
            "https://gifconvert.vxtwitter.com/convert.avif?url=foo",
            "https://video.twimg.com/tweet_video/abc.mp4",
        ] {
            assert!(is_gif_url(gif), "{gif}");
            assert!(is_ignored(gif), "{gif}");
        }
        // Instagram share links are resolved to canonical post URLs.
        assert!(needs_resolving(
            "https://www.instagram.com/share/BAtje3bc0L"
        ));
    }

    #[test]
    fn known_site_keys() {
        for key in [
            "x:1844012345678901234",
            "bsky:cherry.bsky.social/3l5abcxyz",
            "discord-cdn:attachments/1/2/cat.png",
            "steam:app/1145360",
            "youtube.com/@channel",
            "reddit.com/r/memes",
        ] {
            assert!(is_known_site_key(key), "{key}");
        }
        for key in [
            "rngdle.com/",
            "nytimes.com/games/wordle/index.html",
            "example.com/article?id=5",
            "pbs.twimg.com/media/A.jpg",
            "discord-cdn:emojis/123.webp",
            "gif:cat-1",
            "discord:1/2/3",
        ] {
            assert!(!is_known_site_key(key), "{key}");
        }
    }

    #[test]
    fn picture_sites() {
        assert!(has_pictures("https://fxtwitter.com/a/status/1"));
        assert!(has_pictures("https://www.reddit.com/r/a/comments/b"));
        assert!(!has_pictures("https://youtu.be/abc"));
        assert!(!has_pictures("https://example.com/article"));
    }

    #[test]
    fn short_links() {
        assert!(needs_resolving("https://vm.tiktok.com/ZMabc123/"));
        assert!(needs_resolving("https://vm.vxtiktok.com/ZMabc123/"));
        assert!(needs_resolving("https://vt.vxtiktok.com/ZMabc123/"));
        assert!(needs_resolving("https://vxtiktok.com/t/ZMabc123/"));
        assert!(needs_resolving("https://d.vxtiktok.com/t/ZMabc123/"));
        assert!(needs_resolving("https://www.reddit.com/r/memes/s/AbC123"));
        assert!(needs_resolving("https://old.reddit.com/r/memes/s/AbC123"));
        assert!(needs_resolving("https://rxddit.com/r/memes/s/AbC123"));
        assert!(needs_resolving("https://d.rxddit.com/r/memes/s/AbC123"));
        assert!(needs_resolving("https://pin.it/abc"));
        assert!(!needs_resolving("https://x.com/u/status/1"));
        assert!(!needs_resolving(
            "https://vxtiktok.com/@user/video/7412345678901234567"
        ));
        assert!(!needs_resolving(
            "https://rxddit.com/r/memes/comments/1abcde/x"
        ));
        // Look-alike hosts that merely end with the domain name must not match.
        assert!(!needs_resolving("https://notreddit.com/r/memes/s/AbC123"));
        assert!(!needs_resolving("https://notrxddit.com/r/memes/s/AbC123"));
        assert!(!needs_resolving("https://notvxtiktok.com/t/ZMabc123/"));
    }

    #[test]
    fn reddit_gallery_and_bluesky_handle_case() {
        assert_eq!(
            link_key("https://www.reddit.com/gallery/1abcde"),
            Some("reddit:1abcde".to_string())
        );
        assert!(same(
            "https://www.reddit.com/gallery/1abcde",
            "https://www.reddit.com/r/memes/comments/1abcde/funny_title/"
        ));
        assert!(same(
            "https://rxddit.com/gallery/1abcde",
            "https://redd.it/1abcde"
        ));
        // A subreddit literally named `gallery` is not a gallery post.
        assert_ne!(
            link_key("https://www.reddit.com/r/gallery/top"),
            Some("reddit:top".to_string())
        );
        // Bluesky handles are case-insensitive.
        assert_eq!(
            link_key("https://bsky.app/profile/Cherry.Bsky.Social/post/3l5abcxyz"),
            Some("bsky:cherry.bsky.social/3l5abcxyz".to_string())
        );
        assert!(same(
            "https://bsky.app/profile/Cherry.Bsky.Social/post/3l5abcxyz",
            "https://fxbsky.app/profile/cherry.bsky.social/post/3l5abcxyz"
        ));
    }
}
