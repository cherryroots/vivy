//! "Check Snail": has this message's link or picture been posted in the server before?

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use chrono::Utc;
use futures::stream::{self, StreamExt};
use image::DynamicImage;
use tracing::{debug, info, warn};
use twilight_model::channel::message::component::ButtonStyle;
use twilight_model::channel::message::{MessageReferenceType, MessageType};

use super::fingerprint::{self, Fingerprint};
use super::index::{self, LoadedPicture};
use super::store::{
    self, Candidate, CandidateMatch, Catch, CaughtCandidate, Failure, Indexed, Posted,
    ReplyCleanupAction,
};
use super::{backfill, collect};
use crate::core::{
    BotCtx, Command, CommandCtx, ComponentInteraction, Respond as _, Result, user_error,
};
use crate::util::count;
use crate::util::discord::{
    ChannelId, Draft, GuildId, Message, MessageId, UserId, button, buttons, created_at, emoji,
    error_status, get_message, no_pings,
};

const MAX_CACHED_CALLOUTS: usize = 64;

struct CachedCallout {
    user_id: UserId,
    channel_id: ChannelId,
    target_message: MessageId,
    public_text: String,
    ephemeral_text: String,
    shared: bool,
    seq: u64,
}

#[derive(Default)]
struct CalloutCache {
    entries: HashMap<u32, CachedCallout>,
    next_seq: u64,
}

impl CalloutCache {
    fn insert(
        &mut self,
        user_id: UserId,
        channel_id: ChannelId,
        target_message: MessageId,
        public_text: String,
        ephemeral_text: String,
    ) -> u32 {
        while self.entries.len() >= MAX_CACHED_CALLOUTS {
            let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k)
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        let token = loop {
            let candidate = fastrand::u32(1..=u32::MAX);
            if !self.entries.contains_key(&candidate) {
                break candidate;
            }
        };
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(
            token,
            CachedCallout {
                user_id,
                channel_id,
                target_message,
                public_text,
                ephemeral_text,
                shared: false,
                seq,
            },
        );
        token
    }
}

static CALLOUTS: LazyLock<Mutex<CalloutCache>> =
    LazyLock::new(|| Mutex::new(CalloutCache::default()));

/// At most this many close pictures get the detail check (each needs a download).
const MAX_CANDIDATES: usize = 12;
/// Maximum concurrent Discord/image checks during `still_there` / `same_picture`.
const CHECK_CONCURRENCY: usize = 4;
/// At most this many snails are listed.
const MAX_LISTED: usize = 10;
/// Only messages posted this recently are counted as snails. Edits, late pictures and the
/// catch-up can reach much older messages (a picture from the backfill that loaded on retry,
/// an old message Discord sends again with refreshed previews); reposting is about now.
/// `count_within_days` in the settings, a week by default.
const DAY_SECS: i64 = 24 * 60 * 60;

/// "Check Snail" in a message's Apps menu: was this posted here before?
pub fn check_snail() -> Command {
    Command::message("Check Snail", |ctx| Box::pin(run(ctx))).guild_only()
}

async fn run(ctx: CommandCtx) -> Result<()> {
    let ctx = ctx.ephemeral();
    let guild = ctx
        .guild_id()
        .context("server-only command without a server")?;
    let msg = ctx
        .target_message()
        .context("Check Snail without a message")?
        .clone();
    // Downloads and the detail check take longer than Discord's 3 seconds.
    ctx.defer().await?;
    let (text, callout_token) = match find_snails(&ctx.bot, guild, &msg).await? {
        None => (
            "This message has no links or pictures to check.".to_string(),
            None,
        ),
        Some(res) => {
            let public_text = match (res.snails.is_empty(), res.failed) {
                (true, 0) => "No snails: this hasn't been posted here before.".to_string(),
                (true, _) => "No snails among what could be checked.".to_string(),
                (false, _) => describe(guild, res.author, &res.snails, res.unchecked),
            };
            let mut text = public_text.clone();
            if res.failed > 0 {
                text.push_str(&format!(
                    "\n-# {} couldn't be downloaded, so {} not checked. Try again in a few minutes.",
                    count(res.failed, "picture"),
                    if res.failed == 1 { "it was" } else { "they were" }
                ));
            }
            let tok = if !res.snails.is_empty() {
                let mut cache = CALLOUTS.lock().unwrap_or_else(|e| e.into_inner());
                Some(cache.insert(
                    ctx.author_id(),
                    ctx.channel_id(),
                    msg.id,
                    public_text,
                    text.clone(),
                ))
            } else {
                None
            };
            (text, tok)
        }
    };
    let mut draft = Draft::new().content(text).allowed_mentions(no_pings());
    if let Some(tok) = callout_token {
        draft = draft.components(callout_buttons(tok, false));
    }
    ctx.send(draft).await?;
    Ok(())
}

fn callout_buttons(
    token: u32,
    shared: bool,
) -> Vec<twilight_model::channel::message::component::Component> {
    let btn = if shared {
        button(
            format!("snails:callout:{token}"),
            "Called Out in Channel",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("✅"))
        .disabled(true)
    } else {
        button(
            format!("snails:callout:{token}"),
            "Call Out in Channel",
            ButtonStyle::Primary,
        )
        .emoji(emoji("📢"))
    };
    vec![buttons([btn])]
}

/// Posts a cached Check Snail result publicly in the channel, replying to the reposted message.
pub async fn handle_callout(ctx: &BotCtx, i: &ComponentInteraction, token_str: &str) -> Result<()> {
    let Ok(token) = token_str.parse::<u32>() else {
        return Ok(());
    };
    let entry = {
        let mut cache = CALLOUTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = cache.entries.get_mut(&token) else {
            return Err(user_error(
                "That snail check expired — run `Apps → Check Snail` on the message again.",
            ));
        };
        if item.user_id != i.user.id || item.channel_id != i.channel_id {
            return Err(user_error(
                "You can only call out your own Check Snail result.",
            ));
        }
        if item.shared {
            return Err(user_error("Already called out in this channel!"));
        }
        item.shared = true;
        (
            item.target_message,
            item.public_text.clone(),
            item.ephemeral_text.clone(),
        )
    };

    if let Err(err) = i.defer(ctx).await {
        rollback_callout(token);
        return Err(err);
    }

    let (target_msg, public_text, ephemeral_text) = entry;
    let public_body = format!("{public_text}\n-# Called out by <@{}>", i.user.id);
    let sent = Draft::new()
        .content(public_body.clone())
        .reply_to(target_msg)
        .allowed_mentions(no_pings())
        .send(&ctx.http, i.channel_id)
        .await;
    // If the original message was deleted before Call Out was clicked, Discord rejects `reply_to`
    // with 400/404; fall back to posting cleanly in the channel without a reply reference.
    let final_send = match sent {
        Ok(msg) => Ok(msg),
        Err(err) if matches!(error_status(&err), Some(400 | 404)) => {
            let fallback_body = format!(
                "{public_text}\n-# Called out by <@{}> (original message was deleted)",
                i.user.id
            );
            Draft::new()
                .content(fallback_body)
                .allowed_mentions(no_pings())
                .send(&ctx.http, i.channel_id)
                .await
        }
        Err(err) => Err(err),
    };
    if let Err(err) = final_send {
        warn!("couldn't post snail callout to channel: {err:#}");
        rollback_callout(token);
        let _ = i
            .create_followup(
                ctx,
                Draft::new()
                    .content(format!("⚠️ Couldn't call out in channel: {err:#}"))
                    .ephemeral(),
            )
            .await;
        return Ok(());
    }

    i.edit_response(
        ctx,
        Draft::new()
            .content(ephemeral_text)
            .components(callout_buttons(token, true))
            .allowed_mentions(no_pings()),
    )
    .await?;
    Ok(())
}

fn rollback_callout(token: u32) {
    let mut cache = CALLOUTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = cache.entries.get_mut(&token) {
        item.shared = false;
    }
}

/// An earlier post of the same thing.
#[derive(Debug)]
pub struct Snail {
    pub posted: Posted,
    pub same_link: bool,
}

/// Output of **Check Snail** on a message.
#[derive(Debug)]
pub struct CheckResult {
    pub snails: Vec<Snail>,
    pub unchecked: usize,
    pub failed: usize,
    /// Effective author for `*(self-snail!)*`: the fixed post's author when checking a
    /// link-fix bot's reply, otherwise `msg.author.id`.
    pub author: u64,
}

/// Loads all canonical link keys (and the author, when available) of the message `msg` is
/// replying to. Used when **Check Snail** links a bot's embed-fix reply to the original post.
async fn parent_links_and_author(
    ctx: &BotCtx,
    parent_channel: ChannelId,
    parent_id: MessageId,
    referenced: Option<&Message>,
) -> Result<(Vec<String>, Option<u64>)> {
    let pid = parent_id.get();
    let (mut keys, mut author) = ctx
        .db
        .read(move |conn| {
            let links = store::message_links(conn, pid)?;
            let author = store::resolve_posts(conn, &[pid])?
                .get(&pid)
                .map(|p| p.author);
            Ok((links, author))
        })
        .await?;
    if let Some(parent) = referenced {
        if author.is_none() {
            author = Some(parent.author.id.get());
        }
        for key in index::message_all_link_keys(parent).await {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        return Ok((keys, author));
    }
    if keys.is_empty() || author.is_none() {
        match get_message(&ctx.http, parent_channel, parent_id).await {
            Ok(parent) => {
                if author.is_none() {
                    author = Some(parent.author.id.get());
                }
                for key in index::message_all_link_keys(&parent).await {
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
            }
            Err(err) => debug!(
                message = pid,
                "couldn't read replied-to message for Check Snail: {err}"
            ),
        }
    }
    Ok((keys, author))
}

/// The earlier posts (oldest first, at most [`MAX_LISTED`]), how many more weren't checked,
/// and how many pictures failed to load. None when the message has nothing to check.
///
/// Link-fix replies are linked to the message they reply to: links (and their embed pictures)
/// matching the replied-to message — as well as a bot's reply to a message containing a link
/// — are checked strictly **before** the replied-to message so the fixed post itself is never
/// reported as the earlier post, while genuinely older posts (e.g. from months ago) still are.
pub async fn find_snails(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
) -> Result<Option<CheckResult>> {
    let keys = index::link_keys(msg).await;
    let (pictures, failed) = index::load_pictures(msg).await;
    let failed_count = failed.len();
    let reply = reply_target(msg, guild);

    // Bot reply (e.g. EmbedBabe proxy link or direct media attachment) to a message with links:
    // treat the reply and the fixed post as linked, checking both strictly before `parent_id`.
    if msg.author.bot
        && let Some((parent_channel, parent_id)) = reply
    {
        let (parent_keys, parent_author) = parent_links_and_author(
            ctx,
            parent_channel,
            parent_id,
            msg.referenced_message.as_deref(),
        )
        .await?;
        if !parent_keys.is_empty() {
            let mut linked_keys = keys;
            for key in parent_keys {
                if !linked_keys.contains(&key) {
                    linked_keys.push(key);
                }
            }
            let pic_refs: Vec<&LoadedPicture> = pictures.iter().collect();
            let (snails, unchecked) = earlier_posts_filtered(
                ctx,
                guild,
                parent_id.get(),
                &linked_keys,
                &pic_refs,
                MAX_LISTED,
            )
            .await?;
            return Ok(Some(CheckResult {
                snails,
                unchecked,
                failed: failed_count,
                author: parent_author.unwrap_or(msg.author.id.get()),
            }));
        }
    }

    if keys.is_empty() && pictures.is_empty() && failed.is_empty() {
        return Ok(None);
    }
    if !msg.author.bot {
        save_if_new(ctx, guild, msg, &keys, &pictures, failed).await?;
    }

    // Non-bot reply: items matching a link in the replied-to message are linked to `parent_id`
    // (searched strictly before `parent_id`), while unrelated links/attachments search before `msg.id`.
    if let Some((_, parent_id)) = reply
        && (!keys.is_empty() || pictures.iter().any(|p| p.embed_url.is_some()))
    {
        let mut pic_keys = Vec::with_capacity(pictures.len());
        for pic in &pictures {
            let key = match &pic.embed_url {
                Some(url) => index::resolve_link_key(url).await,
                None => None,
            };
            pic_keys.push(key);
        }
        let mut checked_keys: HashSet<String> = keys.iter().cloned().collect();
        checked_keys.extend(pic_keys.iter().flatten().cloned());
        let replied = replied_link_keys(ctx, guild, msg, &checked_keys).await?;
        if !replied.is_empty() {
            let (linked_keys, own_keys): (Vec<String>, Vec<String>) =
                keys.iter().cloned().partition(|k| replied.contains(k));
            let mut linked_pics = Vec::new();
            let mut own_pics = Vec::new();
            for (pic, key) in pictures.iter().zip(pic_keys.iter()) {
                if key.as_deref().is_some_and(|k| replied.contains(k)) {
                    linked_pics.push(pic);
                } else {
                    own_pics.push(pic);
                }
            }
            if !linked_keys.is_empty() || !linked_pics.is_empty() {
                let (mut snails, mut unchecked) = earlier_posts_filtered(
                    ctx,
                    guild,
                    parent_id.get(),
                    &linked_keys,
                    &linked_pics,
                    MAX_LISTED,
                )
                .await?;
                if (!own_keys.is_empty() || !own_pics.is_empty()) && snails.len() < MAX_LISTED {
                    let (extra, extra_unchecked) = earlier_posts_filtered(
                        ctx,
                        guild,
                        msg.id.get(),
                        &own_keys,
                        &own_pics,
                        MAX_LISTED - snails.len(),
                    )
                    .await?;
                    unchecked = unchecked.saturating_add(extra_unchecked);
                    for s in extra {
                        if !snails.iter().any(|existing| existing.posted == s.posted) {
                            snails.push(s);
                        }
                    }
                    snails.sort_by_key(|s| s.posted.message);
                }
                return Ok(Some(CheckResult {
                    snails,
                    unchecked,
                    failed: failed_count,
                    author: msg.author.id.get(),
                }));
            }
        }
    }

    let pic_refs: Vec<&LoadedPicture> = pictures.iter().collect();
    let (snails, unchecked) =
        earlier_posts_filtered(ctx, guild, msg.id.get(), &keys, &pic_refs, MAX_LISTED).await?;
    Ok(Some(CheckResult {
        snails,
        unchecked,
        failed: failed_count,
        author: msg.author.id.get(),
    }))
}

/// A new message, or one that changed (an edit, a late link preview, or a message read by
/// the startup catch-up): saves its links and pictures, and if what's new in it is a snail,
/// notes that for the control panel's count. A message counts once however often it
/// changes. Nothing is posted: snails are only pointed out when someone asks with Check
/// Snail.
pub async fn on_new_message(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    guard: Option<&index::SyncGuard>,
) -> Result<()> {
    let synced = index::sync_message(ctx, guild, msg, guard).await?;
    count_if_snail(ctx, guild, msg, &synced.new_links, &synced.new_pictures).await
}

/// A failed picture of `msg` downloaded on retry (and was saved): checked like a new
/// picture, so a snail whose picture was slow to load still counts.
pub async fn on_retried_picture(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    picture: LoadedPicture,
) -> Result<()> {
    count_if_snail(ctx, guild, msg, &[], &[picture]).await
}

/// Counts `msg` as caught if any of `links` or `pictures` (what's new in it) was posted
/// before. Only what's new is checked: the rest was checked when it arrived. A message is
/// counted once, and only if it was posted in the last `count_within_days`.
async fn count_if_snail(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    links: &[String],
    pictures: &[LoadedPicture],
) -> Result<()> {
    if links.is_empty() && pictures.is_empty() {
        return Ok(());
    }
    let at = msg.timestamp.as_secs();
    let within = super::settings(ctx).count_within_days.max(1) * DAY_SECS;
    if !recent(at, Utc::now().timestamp(), within) {
        return Ok(());
    }
    let id = msg.id.get();
    if ctx
        .db
        .read(move |conn| Ok(store::is_caught(conn, id)?))
        .await?
    {
        return Ok(());
    }
    let (earlier, _) = earlier_posts(ctx, guild, msg, links, pictures, 1).await?;
    let Some(original) = earlier.into_iter().next() else {
        return Ok(());
    };
    let catch = Catch {
        guild: guild.get(),
        message: id,
        channel: msg.channel_id.get(),
        author: msg.author.id.get(),
        at,
        original: original.posted,
    };
    ctx.db
        .call(move |conn| Ok(store::record_caught(conn, &catch)?))
        .await
}

/// Whether a message posted at `at` is new enough to count as a snail at `now`: no more
/// than `within` seconds old.
fn recent(at: i64, now: i64, within: i64) -> bool {
    now - at <= within
}

/// The message `msg` is replying to within `guild`, if `msg` is a reply (not a forward).
fn reply_target(msg: &Message, guild: GuildId) -> Option<(ChannelId, MessageId)> {
    if let Some(reference) = &msg.reference {
        if reference.kind == MessageReferenceType::Forward {
            return None;
        }
        if reference.guild_id.is_some_and(|g| g != guild) {
            return None;
        }
        if let Some(message_id) = reference.message_id
            && (msg.kind == MessageType::Reply || msg.referenced_message.is_some())
        {
            let channel_id = reference.channel_id.unwrap_or(msg.channel_id);
            return Some((channel_id, message_id));
        }
    }
    msg.referenced_message.as_deref().and_then(|parent| {
        if parent.guild_id.is_some_and(|g| g != guild) {
            return None;
        }
        Some((parent.channel_id, parent.id))
    })
}

/// Drops link keys and link-preview pictures whose canonical link key already appears in the
/// message being replied to (so replying with a fixed/mirror link isn't counted as a snail).
/// Uploaded attachments (`embed_url: None`) and unrelated links in the reply are kept.
fn filter_replied_items<'a>(
    keys: &[String],
    pictures: &'a [LoadedPicture],
    pic_keys: &[Option<String>],
    replied_keys: &HashSet<String>,
) -> (Vec<String>, Vec<&'a LoadedPicture>) {
    if replied_keys.is_empty() {
        return (keys.to_vec(), pictures.iter().collect());
    }
    let kept_keys = keys
        .iter()
        .filter(|k| !replied_keys.contains(*k))
        .cloned()
        .collect();
    let kept_pictures = pictures
        .iter()
        .zip(pic_keys.iter())
        .filter(|(_, key)| !key.as_deref().is_some_and(|k| replied_keys.contains(k)))
        .map(|(pic, _)| pic)
        .collect();
    (kept_keys, kept_pictures)
}

/// Canonical link keys contained in the message `msg` is replying to, when `msg` is a reply
/// and has at least one candidate key in `checked_keys`.
async fn replied_link_keys(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    checked_keys: &HashSet<String>,
) -> Result<HashSet<String>> {
    let (replied, _) = replied_link_keys_inner(ctx, guild, msg, checked_keys, false).await?;
    Ok(replied)
}

/// Shared lookup for [`replied_link_keys`] and [`classify_caught_reply`].
/// Returns `(keys, parent_deleted)`. When `propagate_transient_err` is true, non-4xx errors
/// fetching the replied-to message are returned so background cleanup can retry later.
async fn replied_link_keys_inner(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    checked_keys: &HashSet<String>,
    propagate_transient_err: bool,
) -> Result<(HashSet<String>, bool)> {
    if checked_keys.is_empty() {
        return Ok((HashSet::new(), false));
    }
    let Some((parent_channel, parent_id)) = reply_target(msg, guild) else {
        return Ok((HashSet::new(), false));
    };
    let pid = parent_id.get();
    let mut replied: HashSet<String> = ctx
        .db
        .read(move |conn| Ok(store::message_links(conn, pid)?))
        .await?
        .into_iter()
        .collect();
    if checked_keys.iter().all(|k| replied.contains(k)) {
        return Ok((replied, false));
    }
    if let Some(parent) = msg.referenced_message.as_deref() {
        replied.extend(index::message_all_link_keys(parent).await);
        return Ok((replied, false));
    }
    match get_message(&ctx.http, parent_channel, parent_id).await {
        Ok(parent) => {
            replied.extend(index::message_all_link_keys(&parent).await);
            Ok((replied, false))
        }
        Err(err) if is_not_found(&err) => Ok((replied, true)),
        Err(err) if backfill::is_no_access(&err) || !propagate_transient_err => {
            debug!(
                message = pid,
                "couldn't read replied-to message for snail check: {err}"
            );
            Ok((replied, false))
        }
        Err(err) => Err(err).context("reading replied-to message for snail cleanup"),
    }
}

/// Earlier posts of the same links or pictures, oldest first. Each one is checked before it
/// counts (read again from Discord, and a picture downloaded for the detail check), so this
/// stops once `limit` are confirmed. Also returns how many earlier posts of the same link
/// were left unchecked then; close pictures aren't looked for at all once the limit is hit.
///
/// Links (and their link-preview pictures) that already appear in the message `msg` is
/// replying to are skipped, so replying to a link with a fixed/mirror link isn't snailed.
async fn earlier_posts(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    keys: &[String],
    pictures: &[LoadedPicture],
    limit: usize,
) -> Result<(Vec<Snail>, usize)> {
    let (keys, pictures): (Vec<String>, Vec<&LoadedPicture>) = if reply_target(msg, guild).is_some()
        && (!keys.is_empty() || pictures.iter().any(|p| p.embed_url.is_some()))
    {
        let mut pic_keys = Vec::with_capacity(pictures.len());
        for pic in pictures {
            let key = match &pic.embed_url {
                Some(url) => index::resolve_link_key(url).await,
                None => None,
            };
            pic_keys.push(key);
        }
        let mut checked_keys: HashSet<String> = keys.iter().cloned().collect();
        checked_keys.extend(pic_keys.iter().flatten().cloned());
        let replied = replied_link_keys(ctx, guild, msg, &checked_keys).await?;
        filter_replied_items(keys, pictures, &pic_keys, &replied)
    } else {
        (keys.to_vec(), pictures.iter().collect())
    };
    earlier_posts_filtered(ctx, guild, msg.id.get(), &keys, &pictures, limit).await
}

/// Core earlier-post search on an already-filtered list of link keys and pictures,
/// matching only stored posts strictly older than `before`.
async fn earlier_posts_filtered(
    ctx: &BotCtx,
    guild: GuildId,
    before: u64,
    keys: &[String],
    pictures: &[&LoadedPicture],
    limit: usize,
) -> Result<(Vec<Snail>, usize)> {
    if keys.is_empty() && pictures.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let mut snails = Vec::new();
    let g = guild.get();
    let keys = keys.to_vec();
    let same_links = if keys.is_empty() {
        Vec::new()
    } else {
        ctx.db
            .read(move |conn| Ok(store::same_links(conn, g, &keys, before)?))
            .await?
    };
    let mut allowed_cache = HashMap::<u64, bool>::new();
    for posted in &same_links {
        if let std::collections::hash_map::Entry::Vacant(e) = allowed_cache.entry(posted.channel) {
            let ok = ctx
                .allows_async("snails", Some(guild), ChannelId::new(posted.channel))
                .await;
            e.insert(ok);
        }
    }
    let same_links = filter_allowed_posts(same_links, |channel| {
        allowed_cache.get(&channel.get()).copied().unwrap_or(false)
    });
    let mut link_idx = 0usize;
    while link_idx < same_links.len() && snails.len() < limit {
        let batch_len = (limit - snails.len()).min(CHECK_CONCURRENCY);
        let end = (link_idx + batch_len).min(same_links.len());
        let futs: Vec<_> = same_links[link_idx..end]
            .iter()
            .map(|posted| async move {
                let live = still_there(ctx, posted).await?.is_some();
                Ok::<_, anyhow::Error>((posted.clone(), live))
            })
            .collect();
        let mut results = stream::iter(futs).buffered(CHECK_CONCURRENCY);
        while let Some(res) = results.next().await {
            let (posted, live) = res?;
            if live {
                snails.push(Snail {
                    posted,
                    same_link: true,
                });
            }
        }
        link_idx = end;
    }
    let unchecked = same_links.len().saturating_sub(link_idx);
    if snails.len() >= limit {
        return Ok((snails, unchecked));
    }

    let checked: Vec<Fingerprint> = pictures.iter().map(|p| p.fp.clone()).collect();
    let candidates: Vec<Candidate> = close_pictures(ctx, guild, checked, before)
        .await?
        .into_iter()
        .filter(|c| !snails.iter().any(|s| s.posted == c.posted))
        .collect();
    let mut cand_idx = 0usize;
    while cand_idx < candidates.len() && snails.len() < limit {
        let batch_len = (limit - snails.len()).min(CHECK_CONCURRENCY);
        let end = (cand_idx + batch_len).min(candidates.len());
        let futs: Vec<_> = candidates[cand_idx..end]
            .iter()
            .map(|candidate| {
                let image = &pictures[candidate.checked].image;
                async move {
                    let matched = same_picture(ctx, candidate, image).await?;
                    Ok::<_, anyhow::Error>((candidate.posted.clone(), matched))
                }
            })
            .collect();
        let mut results = stream::iter(futs).buffered(CHECK_CONCURRENCY);
        while let Some(res) = results.next().await {
            let (posted, matched) = res?;
            if matched && !snails.iter().any(|s| s.posted == posted) {
                snails.push(Snail {
                    posted,
                    same_link: false,
                });
            }
        }
        cand_idx = end;
    }
    snails.sort_by_key(|s| s.posted.message);
    Ok((snails, unchecked))
}

/// Drops earlier posts from channels where `[features.snails]` is turned off.
fn filter_allowed_posts(posts: Vec<Posted>, allows: impl Fn(ChannelId) -> bool) -> Vec<Posted> {
    posts
        .into_iter()
        .filter(|posted| allows(ChannelId::new(posted.channel)))
        .collect()
}

/// Saves the checked message too, so later checks find it. Pictures that failed go on the
/// retry list.
async fn save_if_new(
    ctx: &BotCtx,
    guild: GuildId,
    msg: &Message,
    keys: &[String],
    pictures: &[LoadedPicture],
    failed: Vec<Failure>,
) -> Result<()> {
    let found = Indexed {
        guild: guild.get(),
        channel: msg.channel_id.get(),
        message: msg.id.get(),
        author: msg.author.id.get(),
        links: keys.to_vec(),
        pictures: pictures.iter().map(LoadedPicture::stored).collect(),
        failed,
        // Only saved when it wasn't read before, so nothing failed before.
        waiting: Vec::new(),
    };
    let now = Utc::now().timestamp();
    ctx.db
        .call(move |conn| {
            if !store::is_indexed(conn, found.message)? {
                let tx = conn.transaction()?;
                store::save(&tx, &found, now)?;
                tx.commit()?;
            }
            Ok(())
        })
        .await
}

/// Older pictures within the match distance, closest first, at most one per stored picture.
/// Candidates from channels where `[features.snails]` is turned off are skipped before the
/// cap so they never surface or crowd out allowed matches.
async fn close_pictures(
    ctx: &BotCtx,
    guild: GuildId,
    checked: Vec<Fingerprint>,
    before: u64,
) -> Result<Vec<Candidate>> {
    if checked.is_empty() {
        return Ok(Vec::new());
    }
    let g = guild.get();
    let aspects: Vec<f32> = checked.iter().map(|fp| fp.aspect).collect();
    let intervals = fingerprint::merge_aspect_intervals(&aspects);
    if intervals.is_empty() {
        return Ok(Vec::new());
    }
    let checked = std::sync::Arc::new(checked);
    let mut best_map: HashMap<(u64, usize, usize), u32> = HashMap::new();
    // Pass 1: compact 32-byte `hash0` scan on `snail_pictures`.
    for &(min_aspect, max_aspect) in &intervals {
        let mut cursor = (min_aspect as f64, 0u64, -1i64);
        loop {
            // The database thread only reads; comparing a chunk takes a moment of CPU, so it
            // runs on a blocking thread and other features' queries don't wait for it.
            let (rows, next) = ctx
                .db
                .read(move |conn| Ok(store::hash0_after(conn, g, before, max_aspect, cursor)?))
                .await?;
            if !rows.is_empty() {
                let checked = checked.clone();
                let chunk =
                    tokio::task::spawn_blocking(move || store::close_to_hash0(&checked, &rows))
                        .await?;
                for m in chunk {
                    best_map
                        .entry((m.message, m.position, m.checked))
                        .and_modify(|d| *d = (*d).min(m.distance))
                        .or_insert(m.distance);
                }
            }
            match next {
                Some(next_cursor) => cursor = next_cursor,
                None => break,
            }
        }
    }
    // Pass 2: `zstd`-compressed crop scan on `snail_picture_crops` (aspect-gated, thread-local
    // decompression buffer).
    let pass1_best = std::sync::Arc::new(best_map.clone());
    for &(min_aspect, max_aspect) in &intervals {
        let mut cursor = (min_aspect as f64, 0u64, -1i64);
        loop {
            let (rows, next) = ctx
                .db
                .read(move |conn| Ok(store::crops_after(conn, g, before, max_aspect, cursor)?))
                .await?;
            if !rows.is_empty() {
                let checked = checked.clone();
                let pass1 = pass1_best.clone();
                let chunk = tokio::task::spawn_blocking(move || {
                    store::close_to_crops(&checked, &rows, &pass1)
                })
                .await?;
                for m in chunk {
                    best_map
                        .entry((m.message, m.position, m.checked))
                        .and_modify(|d| *d = (*d).min(m.distance))
                        .or_insert(m.distance);
                }
            }
            match next {
                Some(next_cursor) => cursor = next_cursor,
                None => break,
            }
        }
    }
    if best_map.is_empty() {
        return Ok(Vec::new());
    }
    let mut found: Vec<CandidateMatch> = best_map
        .into_iter()
        .map(|((message, position, checked), distance)| CandidateMatch {
            message,
            position,
            checked,
            distance,
        })
        .collect();
    found.sort_by_key(|c| (c.distance, c.message, c.position));

    let mut msg_ids: Vec<u64> = found.iter().map(|c| c.message).collect();
    msg_ids.sort_unstable();
    msg_ids.dedup();
    let posts = ctx
        .db
        .read(move |conn| Ok(store::resolve_posts(conn, &msg_ids)?))
        .await?;

    let mut allowed_cache = HashMap::<u64, bool>::new();
    let mut unique: Vec<Candidate> = Vec::new();
    for m in found {
        let Some(posted) = posts.get(&m.message) else {
            continue;
        };
        let allowed = match allowed_cache.entry(posted.channel) {
            std::collections::hash_map::Entry::Occupied(e) => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let ok = ctx
                    .allows_async("snails", Some(guild), ChannelId::new(posted.channel))
                    .await;
                *e.insert(ok)
            }
        };
        if !allowed {
            continue;
        }
        if !unique
            .iter()
            .any(|u| u.posted == *posted && u.position == m.position)
        {
            unique.push(Candidate {
                posted: posted.clone(),
                position: m.position,
                checked: m.checked,
                distance: m.distance,
            });
            if unique.len() >= MAX_CANDIDATES {
                break;
            }
        }
    }
    Ok(unique)
}

/// Reads a stored message again. None (and forgotten) if it was deleted; None (but kept) if
/// the bot can't read it right now, like a channel it lost access to.
async fn still_there(ctx: &BotCtx, posted: &Posted) -> Result<Option<Message>> {
    let channel = ChannelId::new(posted.channel);
    match get_message(&ctx.http, channel, MessageId::new(posted.message)).await {
        Ok(msg) => Ok(Some(msg)),
        Err(err) if is_not_found(&err) => {
            let id = posted.message;
            ctx.db
                .call(move |conn| Ok(store::forget(conn, id)?))
                .await?;
            Ok(None)
        }
        Err(err) if backfill::is_no_access(&err) => {
            debug!(
                message = posted.message,
                "can't read an earlier message: {err}"
            );
            Ok(None)
        }
        Err(err) => Err(err).context("reading an earlier message"),
    }
}

/// The detail check against a stored picture, downloaded again from its message.
async fn same_picture(ctx: &BotCtx, candidate: &Candidate, image: &DynamicImage) -> Result<bool> {
    let Some(msg) = still_there(ctx, &candidate.posted).await? else {
        return Ok(false);
    };
    let Some(picture) = collect::pictures(&msg).into_iter().nth(candidate.position) else {
        return Ok(false);
    };
    let earlier = match index::load_picture(&picture).await {
        Ok(img) => img,
        Err(err) => {
            debug!("couldn't load the earlier picture for the detail check: {err:#}");
            return Ok(false);
        }
    };
    let image = image.clone();
    let difference =
        tokio::task::spawn_blocking(move || fingerprint::detail_difference(&image, &earlier))
            .await?;
    debug!(
        message = candidate.posted.message,
        distance = candidate.distance,
        difference,
        "detail check"
    );
    Ok(difference <= fingerprint::DETAIL_LIMIT)
}

fn is_not_found(err: &anyhow::Error) -> bool {
    error_status(err) == Some(404)
}

// ---- One-time cleanup of old reply-link catches (Migration 11) ----

/// Caught rows read per batch during the one-time reply-link cleanup.
const CLEANUP_BATCH: usize = 50;
/// Wait after a transient Discord error before retrying the same message.
const CLEANUP_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Summary returned by [`run_reply_cleanup`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplyCleanupReport {
    pub checked: usize,
    pub removed: usize,
    pub updated: usize,
}

/// Spawns the one-time resumable cleanup of old `snail_caught` rows caused by replies
/// repeating a link already in the message they replied to. No-op once finished.
pub fn spawn_reply_cleanup(ctx: &BotCtx) {
    let ctx = ctx.clone();
    ctx.tasks.clone().spawn(async move {
        if let Err(err) = run_reply_cleanup(&ctx).await {
            warn!("snails reply cleanup stopped: {err:#}");
        }
    });
}

/// Runs the one-time resumable cleanup of old `snail_caught` rows. Resumes from the saved
/// `after_message_id` cursor if interrupted by shutdown and clears `snail_reply_cleanup`
/// once every row has been checked.
pub async fn run_reply_cleanup(ctx: &BotCtx) -> Result<ReplyCleanupReport> {
    let Some(mut cursor) = ctx
        .db
        .read(|conn| Ok(store::reply_cleanup_cursor(conn)?))
        .await?
    else {
        return Ok(ReplyCleanupReport::default());
    };
    let gate = ctx.gate("snails");
    let mut report = ReplyCleanupReport::default();
    loop {
        if ctx.shutdown.is_cancelled() {
            return Ok(report);
        }
        let batch = ctx
            .db
            .read(move |conn| {
                Ok(store::caught_for_reply_cleanup(
                    conn,
                    cursor,
                    CLEANUP_BATCH,
                )?)
            })
            .await?;
        if batch.is_empty() {
            ctx.db
                .call(|conn| Ok(store::finish_reply_cleanup(conn)?))
                .await?;
            if report.checked > 0 || report.removed > 0 || report.updated > 0 {
                info!(
                    checked = report.checked,
                    removed = report.removed,
                    updated = report.updated,
                    "snails: cleaned up old reply-link catches"
                );
            }
            return Ok(report);
        }
        for candidate in batch {
            if ctx.shutdown.is_cancelled() {
                return Ok(report);
            }
            let guild = GuildId::new(candidate.guild);
            let action = if !gate.allows_guild(guild) {
                ReplyCleanupAction::Keep
            } else {
                loop {
                    if ctx.shutdown.is_cancelled() {
                        return Ok(report);
                    }
                    match inspect_caught_candidate(ctx, guild, &candidate).await {
                        Ok(action) => break action,
                        Err(err) => {
                            warn!(
                                message = candidate.message,
                                "snails reply cleanup failed transiently, retrying in a minute: {err:#}"
                            );
                            tokio::select! {
                                _ = ctx.shutdown.cancelled() => return Ok(report),
                                _ = tokio::time::sleep(CLEANUP_RETRY_AFTER) => {}
                            }
                        }
                    }
                }
            };
            report.checked += 1;
            match &action {
                ReplyCleanupAction::Keep => {}
                ReplyCleanupAction::Remove => report.removed += 1,
                ReplyCleanupAction::UpdateOriginal(_) => report.updated += 1,
            }
            let msg_id = candidate.message;
            ctx.db
                .call(move |conn| Ok(store::advance_reply_cleanup(conn, msg_id, action)?))
                .await?;
            cursor = msg_id;
        }
    }
}

/// Fetches one caught message from Discord and decides whether it should stay in
/// `snail_caught`, update its `original_id`, or be removed as a reply-link false positive.
async fn inspect_caught_candidate(
    ctx: &BotCtx,
    guild: GuildId,
    candidate: &CaughtCandidate,
) -> Result<ReplyCleanupAction> {
    let msg = match get_message(
        &ctx.http,
        ChannelId::new(candidate.channel),
        MessageId::new(candidate.message),
    )
    .await
    {
        Ok(msg) => msg,
        // Deleted or no access: can't inspect reply metadata, leave the historical catch alone.
        Err(err) if backfill::is_no_access(&err) => {
            debug!(
                message = candidate.message,
                "snails reply cleanup skipping unreadable caught message: {err}"
            );
            return Ok(ReplyCleanupAction::Keep);
        }
        Err(err) => return Err(err).context("fetching caught snail message"),
    };
    classify_caught_reply(ctx, guild, candidate, &msg).await
}

/// Classifies a fetched `snail_caught` message under the reply-link exclusion rule.
async fn classify_caught_reply(
    ctx: &BotCtx,
    guild: GuildId,
    candidate: &CaughtCandidate,
    msg: &Message,
) -> Result<ReplyCleanupAction> {
    let Some((_, parent_id)) = reply_target(msg, guild) else {
        return Ok(ReplyCleanupAction::Keep);
    };
    let id = candidate.message;
    let mut keys = ctx
        .db
        .read(move |conn| Ok(store::message_links(conn, id)?))
        .await?;
    for key in index::link_keys(msg).await {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let pictures = collect::pictures(msg);
    if keys.is_empty() && !pictures.iter().any(|p| p.embed_url.is_some()) {
        return Ok(ReplyCleanupAction::Keep);
    }

    let mut pic_keys = Vec::with_capacity(pictures.len());
    for pic in &pictures {
        let key = match &pic.embed_url {
            Some(url) => index::resolve_link_key(url).await,
            None => None,
        };
        pic_keys.push(key);
    }
    let mut checked_keys: HashSet<String> = keys.iter().cloned().collect();
    checked_keys.extend(pic_keys.iter().flatten().cloned());

    let (replied, parent_deleted) =
        replied_link_keys_inner(ctx, guild, msg, &checked_keys, true).await?;
    if replied.is_empty() {
        // If the replied-to message was deleted after the link-fixer replied, `snail_links`
        // no longer has it and Discord returns 404. When the catch's original post was that
        // exact parent and this reply only had links (no uploaded attachments), it was a
        // reply-link catch.
        if parent_deleted
            && candidate.original == Some(parent_id.get())
            && !keys.is_empty()
            && msg.attachments.is_empty()
        {
            return Ok(ReplyCleanupAction::Remove);
        }
        return Ok(ReplyCleanupAction::Keep);
    }

    let remaining_keys: Vec<String> = keys
        .iter()
        .filter(|k| !replied.contains(*k))
        .cloned()
        .collect();
    let remaining_pics: Vec<(usize, collect::Picture)> = pictures
        .into_iter()
        .enumerate()
        .zip(pic_keys.iter())
        .filter(|(_, key)| !key.as_deref().is_some_and(|k| replied.contains(k)))
        .map(|(indexed_pic, _)| indexed_pic)
        .collect();

    let dropped_anything =
        remaining_keys.len() < keys.len() || remaining_pics.len() < pic_keys.len();
    if !dropped_anything {
        return Ok(ReplyCleanupAction::Keep);
    }
    if remaining_keys.is_empty() && remaining_pics.is_empty() {
        return Ok(ReplyCleanupAction::Remove);
    }

    // The reply also had unrelated links or uploaded attachments: keep the catch if any of
    // those are still a snail on their own.
    if !remaining_keys.is_empty() {
        let (earlier, _) =
            earlier_posts_filtered(ctx, guild, msg.id.get(), &remaining_keys, &[], 1).await?;
        if let Some(hit) = earlier.into_iter().next() {
            return Ok(if candidate.original == Some(hit.posted.message) {
                ReplyCleanupAction::Keep
            } else {
                ReplyCleanupAction::UpdateOriginal(hit.posted)
            });
        }
    }
    if !remaining_pics.is_empty() {
        let (loaded, failed) = index::load_all(msg, &remaining_pics).await;
        let loaded_refs: Vec<&LoadedPicture> = loaded.iter().collect();
        let (earlier, _) =
            earlier_posts_filtered(ctx, guild, msg.id.get(), &[], &loaded_refs, 1).await?;
        if let Some(hit) = earlier.into_iter().next() {
            return Ok(if candidate.original == Some(hit.posted.message) {
                ReplyCleanupAction::Keep
            } else {
                ReplyCleanupAction::UpdateOriginal(hit.posted)
            });
        }
        // Conservatively keep if a non-replied picture couldn't be downloaded to re-verify.
        if !failed.is_empty() {
            return Ok(ReplyCleanupAction::Keep);
        }
    }
    Ok(ReplyCleanupAction::Remove)
}

/// The reply listing `snails`, plus a line for the `unchecked` ones not listed.
/// Flags self-reposts with `(self-snail!)` and includes relative `<t:{when}:R>` timestamps.
/// Enforces a strict character budget so the reply (plus any callout/failed footer) never
/// exceeds Discord's 2,000-character message limit.
fn describe(guild: GuildId, target_author: u64, snails: &[Snail], unchecked: usize) -> String {
    const DESCRIBE_BUDGET: usize = 1820;
    let mut text = String::from("🐌 **Snail!** This was posted before:");
    let mut extra_omitted = 0usize;
    for (idx, snail) in snails.iter().enumerate() {
        let p = &snail.posted;
        let when = created_at(MessageId::new(p.message)).timestamp();
        let what = if snail.same_link {
            "same link"
        } else {
            "same picture"
        };
        let self_tag = if p.author == target_author {
            " *(self-snail!)*"
        } else {
            ""
        };
        // A masked link and a channel chip keep each line short on a phone.
        let line = format!(
            "\n- <t:{when}:R> (<t:{when}:d>) <@{}> in <#{}>, {what}{self_tag}: [jump](https://discord.com/channels/{guild}/{}/{})",
            p.author, p.channel, p.channel, p.message
        );
        if idx > 0 && text.chars().count() + line.chars().count() > DESCRIBE_BUDGET {
            extra_omitted = snails.len() - idx;
            break;
        }
        text.push_str(&line);
    }
    let total_more = unchecked.saturating_add(extra_omitted);
    if total_more > 0 {
        text.push_str(&format!(
            "\n…and {} not shown here.",
            count(total_more, "more earlier post")
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_recent_messages_count() {
        let (now, week) = (1_800_000_000, 7 * DAY_SECS);
        assert!(recent(now, now, week));
        assert!(recent(now - 3 * 86_400, now, week));
        assert!(!recent(now - 8 * 86_400, now, week));
        assert!(recent(now - 8 * 86_400, now, 30 * DAY_SECS));
        // A message from 2023 that an edit or a retry brings back.
        assert!(!recent(1_685_302_717, now, week));
    }

    #[test]
    fn earlier_posts_respect_channel_gate() {
        let config = crate::Config::parse(
            r#"
            [features.snails]
            deny_channels = [20]
            "#,
        )
        .unwrap();
        let gate = config.gate("snails");
        let guild = Some(GuildId::new(1));
        let posts = vec![
            Posted {
                message: 1,
                channel: 10,
                author: 100,
            },
            Posted {
                message: 2,
                channel: 20,
                author: 101,
            },
            // Thread 21 inside denied parent 20.
            Posted {
                message: 3,
                channel: 21,
                author: 102,
            },
        ];
        let allowed = filter_allowed_posts(posts, |ch| {
            let parent = (ch.get() == 21).then_some(ChannelId::new(20));
            gate.allows(guild, ch, parent)
        });
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].message, 1);
    }

    #[test]
    fn describe_includes_relative_timestamp_and_self_snail_callout() {
        let snails = vec![
            Snail {
                posted: Posted {
                    message: 1_200_000_000_000_000_000,
                    channel: 10,
                    author: 42,
                },
                same_link: true,
            },
            Snail {
                posted: Posted {
                    message: 1_200_000_000_000_000_001,
                    channel: 11,
                    author: 99,
                },
                same_link: false,
            },
        ];
        let text = describe(GuildId::new(1), 42, &snails, 0);
        assert!(text.contains(":R>"), "missing relative timestamp: {text}");
        assert!(
            text.contains("(self-snail!)"),
            "missing self-snail callout: {text}"
        );
        // Only the matching author gets the self-snail tag.
        assert_eq!(text.matches("(self-snail!)").count(), 1);

        let rows = serde_json::to_value(callout_buttons(7, false)).unwrap();
        assert_eq!(rows[0]["components"][0]["custom_id"], "snails:callout:7");
        assert_eq!(rows[0]["components"][0]["label"], "Call Out in Channel");
    }

    #[test]
    fn reply_target_recognizes_replies_and_ignores_forwards() {
        use serde_json::json;

        let guild = GuildId::new(10);

        let plain = crate::util::discord::test_message(json!({
            "id": "100",
            "channel_id": "20",
            "content": "https://fxtwitter.com/u/status/1"
        }));
        assert_eq!(reply_target(&plain, guild), None);

        let reply = crate::util::discord::test_message(json!({
            "id": "101",
            "channel_id": "20",
            "type": 19,
            "message_reference": {
                "type": 0,
                "message_id": "99",
                "channel_id": "20",
                "guild_id": "10"
            },
            "content": "https://fxtwitter.com/u/status/1"
        }));
        assert_eq!(
            reply_target(&reply, guild),
            Some((ChannelId::new(20), MessageId::new(99)))
        );

        let cross_guild = crate::util::discord::test_message(json!({
            "id": "102",
            "channel_id": "20",
            "type": 19,
            "message_reference": {
                "type": 0,
                "message_id": "99",
                "channel_id": "20",
                "guild_id": "999"
            }
        }));
        assert_eq!(reply_target(&cross_guild, guild), None);

        let forward = crate::util::discord::test_message(json!({
            "id": "103",
            "channel_id": "20",
            "type": 0,
            "message_reference": {
                "type": 1,
                "message_id": "99",
                "channel_id": "20",
                "guild_id": "10"
            }
        }));
        assert_eq!(reply_target(&forward, guild), None);
    }

    #[test]
    fn filter_replied_items_drops_only_matching_links_and_embed_pictures() {
        let blank_pic = |position: usize, embed_url: Option<&str>| LoadedPicture {
            position,
            source: format!("src/{position}.png"),
            embed_url: embed_url.map(str::to_string),
            image: DynamicImage::new_rgb8(1, 1),
            fp: Fingerprint {
                aspect: 1.0,
                hashes: vec![0; fingerprint::HASHES * fingerprint::HASH_BYTES],
            },
        };
        let keys = vec!["x:123".to_string(), "youtube:abc".to_string()];
        let pictures = vec![
            blank_pic(0, None),
            blank_pic(1, Some("https://fxtwitter.com/u/status/123")),
            blank_pic(2, Some("https://x.com/u/status/999")),
        ];
        let pic_keys = vec![None, Some("x:123".to_string()), Some("x:999".to_string())];
        let replied: HashSet<String> = ["x:123".to_string()].into_iter().collect();

        let (kept_keys, kept_pics) = filter_replied_items(&keys, &pictures, &pic_keys, &replied);
        assert_eq!(kept_keys, ["youtube:abc"]);
        let kept_positions: Vec<usize> = kept_pics.iter().map(|p| p.position).collect();
        assert_eq!(kept_positions, [0, 2]);
    }
}
