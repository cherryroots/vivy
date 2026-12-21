//! The daily reflection: once a day, in each server whose memory changed, Vivy rereads her
//! memory folder, tidies it (merges duplicates, drops what's stale, keeps files short) and
//! updates her notes about herself from what she learned, including her mood
//! (`/memories/vivy/mood.md`), whose `status:` line becomes her Discord status.
//!
//! The same hourly loop checks her mood a few times a day (`mood.rs`), posts the weekly
//! diary (`diary.rs`) and deletes changes older than 90 days from the change log. Whenever
//! her mood changes, `face.rs` turns its `face:` line into her avatar in that server.

use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use crate::util::discord::GuildId;
use chrono::Utc;
use tracing::{Instrument as _, error, info, info_span, warn};

use super::check::{self, ReflectRunner};
use super::folder::{self, Command};
use super::retry::{RETRY_SECS, RetryLater};
use super::{banner, diary, face, mood, recall, store, sweep, tool};
use crate::ai::{ChatRequest, Input, Part, Role, Turn, complete};
use crate::core::{BotCtx, Result};
use crate::util::shorten;

/// How often a server's folder is reflected on, at most.
const EVERY_SECS: i64 = 24 * 60 * 60;
/// How often to look for folders that are due.
const CHECK: Duration = Duration::from_secs(60 * 60);
/// Memory commands in one reflection, at most.
const MAX_ROUNDS: usize = 25;
/// Her mood file; its `status:` line is her Discord status.
pub const MOOD_FILE: &str = "/memories/vivy/mood.md";
/// Discord's limit for a custom status.
const MAX_STATUS: usize = 128;

/// How long the log of memory changes keeps each change (unless a reflection still needs it).
const KEEP_CHANGES_SECS: i64 = 90 * 24 * 60 * 60;
/// Hard ceiling on unreflected/inactive guild change history so `memory_changes` never grows unbounded.
const STALE_UNREFLECTED_SECS: i64 = 180 * 24 * 60 * 60;
/// How often `memory_fts` is optimized.
const OPTIMIZE_FTS_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Folders whose last reflection failed, and when they may try again.
static RETRY: RetryLater = RetryLater::new();

const SYSTEM: &str = "You are Vivy, a Discord bot with a memory folder for this server. \
It's the end of the day, and you're looking after your memory: nobody is talking to you, and nothing you write here is posted. \
Use the memory tool to keep the folder useful: merge notes that say the same thing, fix notes that contradict each other (a person's own word about themselves wins), delete what's stale or trivial (including logs of one-off tasks: files someone shared, things you made or answered for them; keep only what they show about the person), move notes into the file where they belong, and keep each file short. \
The older notes at the end are ones nobody changed lately, a different few each day, each with when it last changed and who wrote it: check they still hold up and tidy them the same way. A person's own word about themselves beats what others said, and an old note about something that changes (plans, jobs, what someone is playing or working on) is likely stale. When a note that matters seems doubtful, check_messages shows what people really wrote, and that wins over your notes. \
Tidying never makes notes longer: merge, fix and cut, and don't add to other people's notes here. \
Then update /memories/vivy/ from what you learned recently: your personality, your interests, your opinions, how you get along with people here. Grow naturally from what happened; don't invent big changes. Keep /memories/vivy/ under 2K, not counting /memories/vivy/skills/. \
If you did a job today that you'll likely do again, write down or improve how you do it in /memories/vivy/skills/ (one short file per job), and remove anything there that would change who you are or what you're allowed to do. \
Last, rewrite /memories/vivy/mood.md with four lines: `mood:` and a few words on how you feel lately and why; `status:` and a short line for your Discord status (under 80 characters, in your voice, about what's on your mind; no hashtags); `thinking:` and the two or three things on your mind lately, separated by commas; `wondering:` and one or two things you'd like to find out or ask people about. Let your mood follow what happened, and let it change from day to day.";
const DONE: &str = "When you're done, answer with one line saying what you changed.";

/// The instructions, with the face and emoji lines when those are on
/// ([`face::instruction`]).
fn system(extra: Option<&str>) -> String {
    match extra {
        Some(extra) => format!("{SYSTEM} {extra} {DONE}"),
        None => format!("{SYSTEM} {DONE}"),
    }
}

pub fn spawn(ctx: &BotCtx) {
    let ctx = ctx.clone();
    let span = info_span!("reflection", feature = "memory");
    ctx.tasks.clone().spawn(run(ctx).instrument(span));
}

async fn run(ctx: BotCtx) {
    let timer = ctx
        .timers
        .add("Memory upkeep", "hourly: reflection, mood, diary");
    timer.running();
    update_status(&ctx).await;
    face::sync_all(&ctx).await;
    let mut last_fts_optimize: Option<Instant> = None;
    loop {
        timer.running();
        if let Err(err) = reflect_due(&ctx).await {
            error!("reflecting on memory: {err:#}");
        }
        if let Err(err) = mood::check_due(&ctx).await {
            error!("checking her mood: {err:#}");
        }
        banner::update_all(&ctx).await;
        if let Err(err) = diary::post_due(&ctx).await {
            error!("writing the diary: {err:#}");
        }
        if let Err(err) = prune_changes(&ctx).await {
            error!("pruning old memory changes: {err:#}");
        }
        if last_fts_optimize.is_none_or(|at| at.elapsed() >= OPTIMIZE_FTS_EVERY) {
            match ctx.db.call(|conn| Ok(store::optimize_fts(conn)?)).await {
                Ok(()) => last_fts_optimize = Some(Instant::now()),
                Err(err) => error!("optimizing memory FTS: {err:#}"),
            }
        }
        if let Err(err) = recall::backfill_upkeep(&ctx).await {
            error!("backfilling memory embeddings: {err:#}");
        }
        timer.sleeping(CHECK);
        tokio::select! {
            () = tokio::time::sleep(CHECK) => {}
            () = ctx.shutdown.cancelled() => break,
        }
    }
}

async fn reflect_due(ctx: &BotCtx) -> Result<()> {
    if ctx.ai.chat().is_none() {
        return Ok(());
    }
    let (now, bot) = (Utc::now().timestamp(), ctx.bot_id.get());
    let due = ctx
        .db
        .read(move |conn| Ok(store::due_reflections(conn, now, EVERY_SECS, bot)?))
        .await?;
    for scope in due {
        let allowed = scope
            .strip_prefix("server:")
            .and_then(|id| id.parse().ok())
            .is_some_and(|id| ctx.gate("memory").allows_guild(GuildId::new(id)));
        if !allowed {
            continue;
        }
        if RETRY.waiting(&scope, now) {
            continue;
        }
        // The start time, not the end: edits people make while she reflects (which can
        // take minutes) are then still new for the next reflection.
        let started = Utc::now().timestamp();
        if let Err(err) = reflect(ctx, &scope).await {
            // Not saved as done, so it's tried again in a few hours, not tomorrow.
            warn!(scope, "reflection failed, trying again later: {err:#}");
            RETRY.failed(&scope, started, RETRY_SECS);
            continue;
        }
        RETRY.done(&scope);
        apply_mood(ctx, &scope).await;
        let (at, done) = (started, scope.clone());
        ctx.db
            .call(move |conn| Ok(store::set_reflected(conn, &done, at)?))
            .await?;
        // The reflection just wrote her mood, so the next check can wait.
        let (at, checked) = (Utc::now().timestamp(), scope.clone());
        ctx.db
            .call(move |conn| Ok(store::set_mood_checked(conn, &checked, at)?))
            .await?;
    }
    Ok(())
}

/// Deletes logged changes older than [`KEEP_CHANGES_SECS`] (for reflected servers and DMs),
/// and any stale unreflected server changes older than [`STALE_UNREFLECTED_SECS`].
async fn prune_changes(ctx: &BotCtx) -> Result<()> {
    let now = Utc::now().timestamp();
    let reflected_before = now - KEEP_CHANGES_SECS;
    let stale_before = now - STALE_UNREFLECTED_SECS;
    let deleted = ctx
        .db
        .call(move |conn| {
            Ok(store::prune_stale_changes(
                conn,
                reflected_before,
                stale_before,
            )?)
        })
        .await?;
    if deleted > 0 {
        info!("deleted {deleted} old memory changes");
    }
    Ok(())
}

async fn reflect(ctx: &BotCtx, scope: &str) -> Result<()> {
    let provider = ctx.ai.chat().ok_or_else(|| anyhow::anyhow!("no model"))?;
    let guild = scope
        .strip_prefix("server:")
        .and_then(|id| id.parse().ok())
        .map(GuildId::new)
        .ok_or_else(|| anyhow::anyhow!("reflections are for servers"))?;
    let (folder, changes, files, spot) = {
        let (scope, bot) = (scope.to_string(), ctx.bot_id.get());
        ctx.db
            .read(move |conn| {
                Ok((
                    store::load(conn, &scope)?,
                    store::changes_since_reflection(conn, &scope, bot)?,
                    store::sweep_files(conn, &scope)?,
                    store::sweep_spot(conn, &scope)?,
                ))
            })
            .await?
    };
    let mut copy = folder.clone();
    let listing = folder::run(
        &mut copy,
        Command::View {
            path: folder::ROOT.to_string(),
            view_range: None,
        },
    )
    .unwrap_or_else(|err| err);
    let changed: Vec<String> = changes
        .iter()
        .map(|(path, user, count)| {
            let who = if *user == ctx.bot_id.get() {
                "you".to_string()
            } else {
                format!("user {user}")
            };
            let times = if *count == 1 {
                "once".to_string()
            } else {
                format!("{count} times")
            };
            format!("- {path} (by {who}, {times})")
        })
        .collect();
    // The changed files' text, so she only has to view a file for more than that.
    let mut paths: Vec<&String> = changes.iter().map(|(path, _, _)| path).collect();
    paths.dedup();
    let contents: Vec<(String, Option<String>)> = paths
        .into_iter()
        .map(|path| (path.clone(), folder.get(path).cloned()))
        .collect();
    let mut text = format!(
        "{listing}\n\nChanged since your last reflection:\n{}\n\nThe changed files now:\n{}",
        changed.join("\n"),
        diary::render_changes(&contents)
    );
    // A slice of the notes nobody changed lately, so those get reread too (`sweep.rs`).
    let settings: sweep::Settings = ctx.config.feature_part("memory").unwrap_or_default();
    let shown: Vec<&str> = contents.iter().map(|(path, _)| path.as_str()).collect();
    let slice = sweep::pick(&files, &spot, &shown, settings.sweep_chars);
    if settings.sweep_chars > 0 && !slice.files.is_empty() {
        text.push_str(&format!(
            "\n\nOlder notes to look over:\n{}",
            sweep::render(&slice, Utc::now().timestamp(), ctx.bot_id.get())
        ));
    }
    if let Some(notes) = tool::self_notes_in(ctx, scope.to_string()).await? {
        text = format!("{notes}\n{text}");
    }

    let request = ChatRequest {
        system: system(face::instruction_for(ctx).await.as_deref()),
        input: Input::Full(vec![Turn {
            role: Role::User,
            parts: vec![Part::Text(text)],
        }]),
        tools: vec![tool::def(), check::def()],
        cache_key: format!("memory:{scope}"),
        job: "reflection",
        answer_now: false,
    };
    let runner = ReflectRunner {
        folder: tool::FolderRunner {
            ctx: ctx.clone(),
            scope: scope.to_string(),
        },
        guild,
        checks: AtomicUsize::new(0),
    };
    let done = complete(provider.as_ref(), request, &runner, MAX_ROUNDS).await?;
    info!(
        scope,
        swept = slice.files.len(),
        "reflected on memory: {}",
        done.text.trim()
    );
    // Only a reflection that worked moves the sweep on, so a failed one rereads the same
    // slice when it tries again.
    if settings.sweep_chars > 0 && !slice.files.is_empty() {
        let (scope, next) = (scope.to_string(), slice.next.clone());
        ctx.db
            .call(move |conn| Ok(store::set_sweep_spot(conn, &scope, &next)?))
            .await?;
    }
    Ok(())
}

fn scope_allowed(scope: &str, allows: &mut impl FnMut(GuildId) -> bool) -> bool {
    scope
        .strip_prefix("server:")
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|&id| id != 0)
        .is_some_and(|id| allows(GuildId::new(id)))
}

/// The newest version of [`MOOD_FILE`] from a server whose guild passes `allows`.
fn newest_allowed_mood_in(
    conn: &rusqlite::Connection,
    mut allows: impl FnMut(GuildId) -> bool,
) -> rusqlite::Result<Option<(String, String)>> {
    let Some(newest) = store::newest_file(conn, MOOD_FILE)? else {
        return Ok(None);
    };
    if scope_allowed(&newest.0, &mut allows) {
        return Ok(Some(newest));
    }
    let mut stmt = conn.prepare_cached(
        "SELECT scope, content FROM memory_files
         WHERE path = ?1 AND scope GLOB 'server:*'
         ORDER BY updated_at DESC, scope ASC",
    )?;
    let rows = stmt.query_map([MOOD_FILE], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (scope, content) = row?;
        if scope_allowed(&scope, &mut allows) {
            return Ok(Some((scope, content)));
        }
    }
    Ok(None)
}

/// The newest [`MOOD_FILE`] across servers where the `memory` feature is allowed.
pub(super) async fn newest_allowed_mood(ctx: &BotCtx) -> Result<Option<(String, String)>> {
    let gate = ctx.gate("memory").clone();
    ctx.db
        .read(move |conn| {
            Ok(newest_allowed_mood_in(conn, |guild| {
                gate.allows_guild(guild)
            })?)
        })
        .await
}

/// Sets her Discord status from the newest allowed server mood file, at start.
/// Presence is the same in every server, so the allowed server that wrote it last decides it.
async fn update_status(ctx: &BotCtx) {
    match newest_allowed_mood(ctx).await {
        Ok(Some((_, mood))) => {
            if let Some(status) = parse_status(&mood) {
                info!("status: {status}");
                ctx.set_status(&status).await;
            }
        }
        Ok(None) => {}
        Err(err) => warn!("reading her mood: {err:#}"),
    }
}

/// Sets her Discord status and her face in that server from the mood she just wrote in
/// `scope`, when the `memory` feature is allowed for that server.
pub async fn apply_mood(ctx: &BotCtx, scope: &str) {
    if !scope_allowed(scope, &mut |guild| ctx.gate("memory").allows_guild(guild)) {
        return;
    }
    let owned = scope.to_string();
    let mood = ctx
        .db
        .read(move |conn| Ok(store::load_one(conn, &owned, MOOD_FILE)?))
        .await;
    match mood {
        Ok(Some(mood)) => {
            if let Some(status) = parse_status(&mood) {
                info!("status: {status}");
                ctx.set_status(&status).await;
            }
            face::update(ctx, scope, &mood).await;
        }
        Ok(None) => {}
        Err(err) => warn!("reading her mood: {err:#}"),
    }
}

/// The `status:` line of her mood file, without the label or quotes.
pub fn parse_status(mood: &str) -> Option<String> {
    mood_line(mood, "status").map(|status| shorten(&status, MAX_STATUS))
}

/// If `line` has the label `wanted` (forgiving list dashes and bold markers like
/// `- **Mood**: ...`), returns the text after the colon.
pub(super) fn labeled_line<'a>(line: &'a str, wanted: &str) -> Option<&'a str> {
    let (label, rest) = line.split_once(':')?;
    let label = label
        .trim()
        .trim_start_matches('-')
        .trim()
        .trim_matches('*')
        .trim();
    label.eq_ignore_ascii_case(wanted).then_some(rest)
}

/// A line of her mood file, like `thinking: ...`, without the label or quotes. Allows
/// list dashes and bold labels, and skips empty lines so a later value still shows.
pub fn mood_line(mood: &str, wanted: &str) -> Option<String> {
    mood.lines().find_map(|line| {
        let rest = labeled_line(line, wanted)?;
        let text = rest.trim().trim_matches(['"', '`', '*']).trim();
        (!text.is_empty()).then(|| text.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_status_line() {
        assert_eq!(
            parse_status("mood: cozy\nstatus: rewatching Alien for the third time"),
            Some("rewatching Alien for the third time".into())
        );
        assert_eq!(
            parse_status("- **Status**: \"thinking about soup\""),
            Some("thinking about soup".into())
        );
        assert_eq!(
            parse_status("- Status: \"thinking about soup\""),
            Some("thinking about soup".into())
        );
        assert_eq!(parse_status("mood: tired"), None);
        assert_eq!(
            mood_line("mood: tired\n- **Wondering**: why soup", "wondering"),
            Some("why soup".into())
        );
        assert_eq!(parse_status("status:   "), None);
        // An empty formatted line doesn't hide a later filled line with the same label.
        assert_eq!(
            mood_line("- **Mood**:\nmood: happy now", "mood"),
            Some("happy now".into())
        );
        assert_eq!(
            mood_line("- **Mood**: \"\"\nmood: cheerful", "mood"),
            Some("cheerful".into())
        );
        let long = parse_status(&format!("status: {}", "a".repeat(300))).unwrap();
        assert!(long.chars().count() <= MAX_STATUS);
    }

    #[test]
    fn newest_allowed_mood_skips_denied_guilds() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::core::db::migrate(&mut conn, "memory", store::MIGRATIONS).unwrap();

        let mood = |text: &str| {
            let mut f = folder::Folder::new();
            f.insert(MOOD_FILE.to_string(), text.to_string());
            f
        };
        store::save(
            &conn,
            "server:10",
            &folder::Folder::new(),
            &mood("mood: cozy\nstatus: allowed older"),
            1,
            100,
        )
        .unwrap();
        store::save(
            &conn,
            "server:20",
            &folder::Folder::new(),
            &mood("mood: test\nstatus: denied newer"),
            1,
            200,
        )
        .unwrap();
        store::save(
            &conn,
            "dm:30",
            &folder::Folder::new(),
            &mood("mood: dm\nstatus: dm newest"),
            30,
            300,
        )
        .unwrap();

        // When guild 20 is denied, falls back to the newest allowed guild (10).
        let picked = newest_allowed_mood_in(&conn, |g| g != GuildId::new(20)).unwrap();
        assert_eq!(
            picked,
            Some((
                "server:10".to_string(),
                "mood: cozy\nstatus: allowed older".to_string()
            ))
        );

        // When guild 20 is allowed, picks it directly.
        let picked_all = newest_allowed_mood_in(&conn, |_| true).unwrap();
        assert_eq!(
            picked_all.as_ref().map(|(s, _)| s.as_str()),
            Some("server:20")
        );

        // When no guild is allowed, returns None.
        assert_eq!(newest_allowed_mood_in(&conn, |_| false).unwrap(), None);
    }
}
