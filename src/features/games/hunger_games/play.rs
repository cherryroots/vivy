//! Running a Hunger Games: `/games hungergames` opens the Reaping in its channel, a task
//! waits for the host to press Start, then posts each round Vivy writes until one tribute
//! is left. Button presses change the Reaping or move the game on.
//!
//! The games now running are kept in [`GAMES`], by channel, so a press can find its game
//! and a channel never has two at once. Nothing is saved: a restart ends the game.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::application::interaction::InteractionDataResolved;

use super::game::{self, Game, Kind, Reward, Round};
use super::last_words::{self, LastWords};
use super::pictures::{self, Easel};
use super::{Settings, ui, writer};
use super::{areas, looks, notes, stats, voice};
use crate::ai::ChatProvider;
use crate::core::events::BotEvent;
use crate::core::{
    BotCtx, CommandCtx, ComponentInteraction, Respond, Response, Result, user_error,
};
use crate::features::games::quotes::QuoteRules;
use crate::features::games::sources::{self, From, Source};
use crate::util::discord::{
    ChannelId, ChannelType, Draft, GuildId, Message, MessageId, Permissions, UserId, display_name,
    member_name, no_pings, start_typing,
};
use crate::util::media::ModelImage;

/// Discord's limit for a user menu, and more than a round's message can hold well.
const MOST_TRIBUTES: usize = 24;

/// Where the Reaping is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Open,
    Started,
    Cancelled,
}

/// Who's entering: the host's picks, then volunteers.
struct Lobby {
    picked: Vec<(u64, String)>,
    volunteers: Vec<(u64, String)>,
    state: State,
    /// Memories and pictures: the host's toggles, off at first.
    extras: ui::Extras,
}

impl Lobby {
    /// Everyone in, picks first, nobody twice, at most `max`.
    fn tributes(&self, max: usize) -> Vec<(u64, String)> {
        let mut all = self.picked.clone();
        for v in &self.volunteers {
            if !all.iter().any(|(id, _)| *id == v.0) {
                all.push(v.clone());
            }
        }
        all.truncate(max);
        all
    }
}

/// A game, from the Reaping to the victor.
struct Running {
    /// Tells this game's buttons from an older game's in the same channel.
    id: u32,
    host: UserId,
    max: usize,
    /// When the Reaping closes, as a Unix time.
    closes_at: i64,
    lobby: Mutex<Lobby>,
    /// Wakes the game's task: Start or Cancel in the Reaping.
    wake: Notify,
    /// Wakes the inter-round timer when the host/admin clicks `Next Round`.
    advance: Notify,
    /// Cancelled when the host/admin stops an active game early so in-flight writes and votes abort.
    ended: CancellationToken,
    /// Set to `Some(user_id)` when the host/admin stops an active game early.
    ended_by: Mutex<Option<u64>>,
    /// The vote for the coming Octagon's prize, while it's open. An async mutex serializes
    /// button updates with closing the vote so a late press can't overwrite the closed message.
    vote: AsyncMutex<Option<Vote>>,
}

/// A vote for an Octagon's prize: which round it belongs to, when it closes (a Unix time),
/// and each voter's pick. Anyone in the channel can vote, once, and change their vote until
/// it closes.
struct Vote {
    round: usize,
    closes_at: i64,
    ballots: HashMap<u64, Reward>,
}

impl Vote {
    /// Each prize and its votes, in the order of the buttons.
    fn counts(&self) -> Vec<(Reward, usize)> {
        Reward::ALL
            .into_iter()
            .map(|r| (r, self.ballots.values().filter(|&&b| b == r).count()))
            .collect()
    }
}

/// The prize with the most votes, picked at random among a tie (or among all of them when
/// nobody voted), and whether it came to chance.
fn winner(counts: &[(Reward, usize)]) -> (Reward, bool) {
    let most = counts.iter().map(|&(_, n)| n).max().unwrap_or(0);
    let top: Vec<Reward> = counts
        .iter()
        .filter(|&&(_, n)| n == most)
        .map(|&(r, _)| r)
        .collect();
    let won = top[fastrand::usize(..top.len())];
    (won, top.len() > 1)
}

/// What a Reaping button or menu press answers with.
enum LobbyReply {
    Update(Box<Draft>),
    Tell(&'static str),
}

impl Running {
    fn ended_by(&self) -> Option<u64> {
        *self.ended_by.lock().unwrap()
    }

    fn request_end(&self, user_id: u64) {
        *self.ended_by.lock().unwrap() = Some(user_id);
        self.ended.cancel();
        self.advance.notify_one();
    }

    /// Builds the Reaping message from a locked `Lobby`.
    fn lobby_draft(&self, lobby: &Lobby) -> Draft {
        let picked: Vec<u64> = lobby.picked.iter().map(|(id, _)| *id).collect();
        let (embed, components) = ui::lobby(
            self.id,
            self.host.get(),
            &lobby.tributes(self.max),
            &picked,
            self.max,
            self.closes_at,
            lobby.extras,
        );
        Draft::new().embed(embed).components(components)
    }

    /// Applies one Reaping action under a single `lobby` lock so a concurrent Start or Cancel
    /// can't be overwritten with live buttons. Returns the reply and whether to wake `run`.
    fn apply_lobby(
        &self,
        action: ui::Action,
        user: UserId,
        in_charge: bool,
        volunteer_name: Option<String>,
        picked: Option<Vec<(u64, String)>>,
    ) -> (LobbyReply, bool) {
        let mut lobby = self.lobby.lock().unwrap();
        if lobby.state != State::Open {
            return (LobbyReply::Tell("The Reaping is over."), false);
        }
        match action {
            ui::Action::Pick => {
                if !in_charge {
                    return (
                        LobbyReply::Tell(
                            "Only the host picks tributes. Press **Volunteer** to enter yourself.",
                        ),
                        false,
                    );
                }
                lobby.picked = picked.unwrap_or_default();
                (
                    LobbyReply::Update(Box::new(self.lobby_draft(&lobby))),
                    false,
                )
            }
            ui::Action::Volunteer => {
                let me = user.get();
                if let Some(at) = lobby.volunteers.iter().position(|(id, _)| *id == me) {
                    lobby.volunteers.remove(at);
                    (
                        LobbyReply::Update(Box::new(self.lobby_draft(&lobby))),
                        false,
                    )
                } else if lobby.picked.iter().any(|(id, _)| *id == me) {
                    (
                        LobbyReply::Tell("The host already picked you, so you're in."),
                        false,
                    )
                } else if lobby.tributes(self.max).len() >= self.max {
                    (LobbyReply::Tell("The arena is full."), false)
                } else {
                    let name = volunteer_name.unwrap_or_else(|| format!("Tribute {me}"));
                    lobby.volunteers.push((me, name));
                    (
                        LobbyReply::Update(Box::new(self.lobby_draft(&lobby))),
                        false,
                    )
                }
            }
            ui::Action::Memories => {
                if !in_charge {
                    return (
                        LobbyReply::Tell("Only the host turns Vivy's memories on or off."),
                        false,
                    );
                }
                lobby.extras.memories = !lobby.extras.memories;
                (
                    LobbyReply::Update(Box::new(self.lobby_draft(&lobby))),
                    false,
                )
            }
            ui::Action::Pictures => {
                if !in_charge {
                    return (
                        LobbyReply::Tell("Only the host turns Vivy's pictures on or off."),
                        false,
                    );
                }
                lobby.extras.pictures = !lobby.extras.pictures;
                (
                    LobbyReply::Update(Box::new(self.lobby_draft(&lobby))),
                    false,
                )
            }
            ui::Action::Teams => {
                if !in_charge {
                    return (
                        LobbyReply::Tell("Only the host turns teams on or off."),
                        false,
                    );
                }
                lobby.extras.teams = !lobby.extras.teams;
                (
                    LobbyReply::Update(Box::new(self.lobby_draft(&lobby))),
                    false,
                )
            }
            ui::Action::Start | ui::Action::Cancel => {
                if !in_charge {
                    return (
                        LobbyReply::Tell("Only the host can start or cancel the Games."),
                        false,
                    );
                }
                let start = action == ui::Action::Start;
                let tributes = lobby.tributes(self.max);
                if start && tributes.len() < 2 {
                    return (
                        LobbyReply::Tell("The Games need at least 2 tributes."),
                        false,
                    );
                }
                lobby.state = if start {
                    State::Started
                } else {
                    State::Cancelled
                };
                let why = if start {
                    "The Reaping is over. Let the Games begin!"
                } else {
                    "The host called off the Games."
                };
                let message = Draft::new()
                    .embed(ui::lobby_closed(&tributes, why))
                    .components(Vec::new());
                (LobbyReply::Update(Box::new(message)), true)
            }
            ui::Action::Prize(_, _)
            | ui::Action::NextRound
            | ui::Action::EndGame
            | ui::Action::EndConfirm(_)
            | ui::Action::EndKeep
            | ui::Action::CancelConfirm(_)
            | ui::Action::CancelKeep
            | ui::Action::Replay => {
                unreachable!("active-game and confirmation actions are handled before apply_lobby")
            }
        }
    }
}

static GAMES: LazyLock<Mutex<HashMap<ChannelId, Arc<Running>>>> = LazyLock::new(Mutex::default);

/// Remembers the last Reaping toggles (`Extras`) per channel for `🔁 Play Again`.
static LAST_EXTRAS: LazyLock<Mutex<HashMap<ChannelId, ui::Extras>>> = LazyLock::new(Mutex::default);

/// Takes the channel off [`GAMES`] when dropped, however the game ends.
struct Leave(ChannelId);

impl Drop for Leave {
    fn drop(&mut self) {
        GAMES.lock().unwrap().remove(&self.0);
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "hungergames",
    desc = "A battle royale between members, written by Vivy, until one is left"
)]
pub struct HungerGames;

/// `/games hungergames`
pub async fn hunger_games(ctx: &CommandCtx) -> Result<()> {
    let guild = ctx
        .guild_id()
        .ok_or_else(|| user_error("The Hunger Games only work in a server."))?;
    let channel = ctx.channel_id();
    let bot = ctx.bot.clone();
    // The quote rules come from `[features.games.who_said_it]` (shared for last words).
    let crate::features::games::Settings {
        who_said_it,
        hunger_games: settings,
        ..
    } = bot.config.feature("games")?;
    let quote_rules = who_said_it.quote_rules();
    let provider = bot.ai.provider(settings.provider).or_else(|| bot.ai.chat());
    let provider = provider.ok_or_else(|| {
        user_error("The Hunger Games need an AI model to write them, and none is set up.")
    })?;
    let (sources, arena) = arena(&bot, guild, channel)?;

    let max = settings.max_tributes.clamp(2, MOST_TRIBUTES);
    let closes_at = Utc::now().timestamp() + settings.lobby_minutes.max(1) as i64 * 60;
    let running = Arc::new(Running {
        id: fastrand::u32(..),
        host: ctx.author_id(),
        max,
        closes_at,
        lobby: Mutex::new(Lobby {
            picked: Vec::new(),
            volunteers: Vec::new(),
            state: State::Open,
            extras: ui::Extras::default(),
        }),
        wake: Notify::new(),
        advance: Notify::new(),
        ended: CancellationToken::new(),
        ended_by: Mutex::new(None),
        vote: AsyncMutex::new(None),
    });
    {
        let mut games = GAMES.lock().unwrap();
        if games.contains_key(&channel) {
            return Err(user_error(
                "A Hunger Games is already running in this channel.",
            ));
        }
        games.insert(channel, running.clone());
    }
    let leave = Leave(channel);

    let (embed, components) = ui::lobby(
        running.id,
        running.host.get(),
        &[],
        &[],
        max,
        closes_at,
        ui::Extras::default(),
    );
    let reply = ctx
        .send(Draft::new().embed(embed).components(components))
        .await?;
    let lobby_message = reply.message(ctx).await?;
    info!(max, "Hunger Games Reaping opened");

    bot.tasks.clone().spawn(async move {
        let setup = Setup {
            guild,
            channel,
            provider,
            arena,
            sources,
            quote_rules,
        };
        run(&bot, setup, &running, lobby_message, &settings).await;
        drop(leave);
    });
    Ok(())
}

/// What a game needs besides its players.
struct Setup {
    guild: GuildId,
    channel: ChannelId,
    provider: Arc<dyn ChatProvider>,
    /// The arena's possible places, name and channel ID (see [`arena`]).
    arena: Vec<Place>,
    /// Where last words are read from.
    sources: Vec<Source>,
    quote_rules: QuoteRules,
}

/// A place in the arena: its channel's name and ID.
type Place = (String, u64);

/// The kinds of channel that can be places in the arena: not voice or stage channels
/// (Cherry's call).
const PLACES: [ChannelType; 3] = [
    ChannelType::GuildText,
    ChannelType::GuildAnnouncement,
    ChannelType::GuildForum,
];

/// The channels everyone can read, for last words, and the arena's possible places in
/// random order: the name and ID of every channel Vivy can see but this one (Cherry: nothing
/// in the server is really hidden, and only the names and links are used). The game keeps
/// as many of those as it has tributes, as the arena's places for the whole game.
fn arena(bot: &BotCtx, guild: GuildId, here: ChannelId) -> Result<(Vec<Source>, Vec<Place>)> {
    if bot.cache.guild(guild).is_none() {
        return Err(user_error(
            "I don't know this server yet. Try again in a minute.",
        ));
    }
    let sources = sources::pick(bot, guild, here, From::Server)?;
    // Without her own member in the cache, every channel the server lists counts.
    let roles = bot
        .cache
        .member(guild, bot.bot_id)
        .map(|m| m.roles().to_vec());
    let can_view = |c: &crate::util::discord::Channel| match &roles {
        Some(roles) => bot
            .permissions_in(guild, bot.bot_id, roles, c)
            .is_none_or(|p| p.contains(Permissions::VIEW_CHANNEL)),
        None => true,
    };
    // The channel the game is played in is left out: it's where everyone watches from,
    // not a place in the arena (often a test thread, too).
    let mut places: Vec<Place> = bot
        .guild_channels(guild)
        .into_iter()
        .filter(|c| c.id != here && PLACES.contains(&c.kind))
        .filter(|c| bot.allows("games", Some(guild), c.id))
        .filter(|c| can_view(c))
        .map(|c| (c.name.clone().unwrap_or_default(), c.id.get()))
        .collect();
    fastrand::shuffle(&mut places);
    Ok((sources, places))
}

/// The Reaping, then the Games.
async fn run(
    bot: &BotCtx,
    setup: Setup,
    running: &Running,
    lobby_message: Message,
    settings: &Settings,
) {
    let closes_in = Duration::from_secs(settings.lobby_minutes.max(1) * 60);
    let closes = tokio::time::Instant::now() + closes_in;
    loop {
        match running.lobby.lock().unwrap().state {
            State::Open => {}
            State::Started => break,
            State::Cancelled => return,
        }
        tokio::select! {
            () = bot.shutdown.cancelled() => return,
            () = running.wake.notified() => {}
            () = tokio::time::sleep_until(closes) => {
                let tributes = {
                    let mut lobby = running.lobby.lock().unwrap();
                    // A Start pressed at the last moment still counts.
                    if lobby.state == State::Started {
                        break;
                    }
                    lobby.state = State::Cancelled;
                    lobby.tributes(running.max)
                };
                let embed = ui::lobby_closed(&tributes, "Nobody pressed Start in time, so the Games are off.");
                let edit = Draft::new().embed(embed).components(Vec::new());
                if let Err(err) = edit.edit(&bot.http, lobby_message.channel_id, lobby_message.id).await {
                    warn!("couldn't close the Hunger Games Reaping: {err}");
                }
                return;
            }
        }
    }
    let (tributes, extras) = {
        let lobby = running.lobby.lock().unwrap();
        (lobby.tributes(running.max), lobby.extras)
    };
    LAST_EXTRAS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(setup.channel, extras);
    info!(
        tributes = tributes.len(),
        memories = extras.memories,
        pictures = extras.pictures,
        teams = extras.teams,
        "Hunger Games started"
    );
    let Setup {
        guild,
        channel,
        provider,
        arena: mut links,
        sources,
        quote_rules,
    } = setup;
    // One place per tribute, the same ones all game, but at most `max_places` (by default
    // one ring of zones around the Octagon, so the map stays readable: Cherry's call).
    links.truncate(
        tributes
            .len()
            .min(settings.max_places.clamp(1, MOST_TRIBUTES)),
    );
    let arena: Vec<String> = links.iter().map(|(name, _)| name.clone()).collect();
    let ids: Vec<u64> = tributes.iter().map(|(id, _)| *id).collect();
    // Last words take a while to read, and aren't needed until the first cannons.
    // Wrapped in `Later` right away so any early exit aborts the background task.
    let words = Later::Working(bot.tasks.spawn(last_words::load(
        bot.clone(),
        guild,
        sources,
        quote_rules,
        ids.clone(),
    )));
    // What each place is like, from her note about what the channels are for, worked out
    // while her notes about the tributes are read.
    let areas = async {
        if !settings.describe_areas {
            return vec![None; arena.len()];
        }
        let channels = notes::channels(bot, guild, channel, lobby_message.id).await;
        areas::describe(provider.clone(), arena.clone(), channels).await
    };
    let notes = async {
        if extras.memories {
            notes::about(bot, guild, channel, lobby_message.id, &ids).await
        } else {
            vec![None; ids.len()]
        }
    };
    let (areas, notes) = tokio::select! {
        () = bot.shutdown.cancelled() => return,
        done = async { tokio::join!(areas, notes) } => done,
    };
    // How the tributes look in her pictures, worked out while she writes the Scatter.
    // Nothing is drawn when the drawing tool isn't there, so then she isn't asked.
    let drawing = extras.pictures && pictures::can_draw(bot, guild, channel);
    let looks = drawing.then(|| {
        looks::Shared::new(bot.tasks.spawn(looks::describe(
            bot.clone(),
            provider.clone(),
            guild,
            tributes.clone(),
            areas.clone(),
        )))
    });
    let _looks_guard = LooksGuard(looks.clone());
    // Who killed whom in this server's earlier Games, for grudges.
    let (guild_id, past_ids) = (guild.get(), ids.clone());
    let past = tokio::select! {
        () = bot.shutdown.cancelled() => return,
        past = bot.db.call(move |conn| Ok(stats::grudges(conn, guild_id, &past_ids)?)) => {
            past.unwrap_or_else(|err| {
                warn!("couldn't read the Hunger Games grudges: {err:#}");
                Vec::new()
            })
        }
    };
    let auto = Duration::from_secs(settings.auto_advance_seconds.max(5));
    let mut game = Game::new(tributes);
    game.places = links.len();
    game.rules = settings.rules();
    game.remember(&past);
    if extras.teams {
        game.pair_up();
    }
    let stage = Stage {
        guild,
        channel,
        lobby: lobby_message.id,
        quality: pictures::quality(&settings.picture_quality, "medium"),
        victor_quality: pictures::quality(&settings.victor_picture_quality, "high"),
    };
    play(
        bot,
        stage,
        running,
        game,
        Writing {
            provider,
            arena,
            areas: Arc::new(areas),
            links,
            notes: Arc::new(notes),
            looks,
        },
        words,
        auto,
    )
    .await;
}

/// Posts each round as Vivy writes it, with its map and close-ups when pictures are on, the
/// fallen after each night, and the victor. The next round starts by itself after `auto`.
async fn play(
    bot: &BotCtx,
    stage: Stage,
    running: &Running,
    mut game: Game,
    mut writing: Writing,
    mut words: Later<HashMap<u64, LastWords>>,
    auto: Duration,
) {
    let channel = stage.channel;
    // Her Gamemaker line, out loud too.
    let speak = |line: String| voice::speak(bot, stage.guild, channel, stage.lobby, line);
    let looks = writing.looks.take();
    let places = writing.arena.clone();
    let links = writing.links.clone();
    let easel = Easel {
        guild: stage.guild,
        channel,
        message: stage.lobby,
        host: running.host,
        quality: stage.quality,
        victor_quality: stage.victor_quality,
    };
    // Whether the channel was told why a picture is missing: once a game is enough.
    let told = Arc::new(AtomicBool::new(false));
    // Writes a round and, with pictures on, draws its map and close-ups right after, so
    // they're posted together. The Scatter's are drawn once it's posted instead: nobody
    // waits on a next round then, and people are already reading.
    let write = |game: &Game, kind: Kind| {
        let (provider, game) = (writing.provider.clone(), game.clone());
        let game_before = game.clone();
        let (arena, notes) = (writing.arena.clone(), writing.notes.clone());
        let (areas, links) = (writing.areas.clone(), links.clone());
        let (ctx, looks) = (bot.clone(), looks.clone());
        bot.tasks.spawn(async move {
            let drawn = looks.is_some();
            let round = writer::write(
                provider,
                game,
                kind,
                arena.clone(),
                areas,
                notes,
                drawn,
                channel.get(),
            )
            .await?;
            let Some(looks) = looks.filter(|_| kind != Kind::Scatter) else {
                return anyhow::Ok((round, Pictures::default()));
            };
            let looks = looks.get().await;
            // The game once this round is played: who carries what by the end of it.
            let mut after = game_before.clone();
            after.apply(round.clone());
            // The round that ends the Games and the victor are drawn with what everyone
            // fought with; other rounds with what everyone carries by the end of it, a
            // looted weapon only in its new hands.
            let at = game_before.rounds.len();
            let burning = game_before.closing(at);
            let weapons = if !after.winners().is_empty() {
                game_before.weapons()
            } else {
                after.weapons_drawn()
            };
            // Fights in the Octagon are zoomed in on the cage; other rounds show the whole
            // map, the last two's too, with little more than the places still open.
            let map = async {
                let Some(picture) = round.picture.as_deref() else {
                    return Ok(None);
                };
                let (prompt, style) = match kind {
                    Kind::Octagon(_) => (
                        looks::cage(looks, &weapons, picture, round.entrants.len()),
                        pictures::CAGE,
                    ),
                    _ => {
                        let alive = game_before.alive();
                        let burning = burning.clone();
                        (
                            looks::prompt(&arena, looks, &weapons, picture, alive, burning),
                            pictures::MAP,
                        )
                    }
                };
                pictures::draw(&ctx, easel, &prompt, style).await.map(Some)
            };
            // After the showdown, the victor up close (a team's survivors), with everyone
            // they killed.
            let victor = async {
                let winners = after.winners();
                if winners.is_empty() {
                    return Ok(None);
                }
                let standing: Vec<usize> = winners
                    .iter()
                    .copied()
                    .filter(|&i| after.tributes[i].alive())
                    .collect();
                let victims: Vec<usize> = winners.iter().flat_map(|&i| after.victims(i)).collect();
                let prompt = looks::victor(looks, &weapons, &standing, &victims);
                pictures::draw(&ctx, easel, &prompt, pictures::VICTORY)
                    .await
                    .map(Some)
            };
            // Each event up close, side by side with the map.
            let scenes = close_ups(looks, &weapons, &round, &links, burning.clone());
            let scenes = draw_all(&ctx, easel, scenes);
            let (map, victor, (scenes, scene_missing)) = tokio::join!(map, victor, scenes);
            let missing = map
                .as_ref()
                .err()
                .or(victor.as_ref().err())
                .copied()
                .or(scene_missing);
            let (map, victor) = (map.ok().flatten(), victor.ok().flatten());
            anyhow::Ok((
                round,
                Pictures {
                    map,
                    scenes,
                    victor,
                    missing,
                },
            ))
        })
    };
    let teams_wanted = running.lobby.lock().unwrap().extras.teams;
    // `text`, not `say`: the teams and grudges in it name people without pinging them.
    for part in ui::intro(&game, teams_wanted) {
        if let Err(err) = text(part).send(&bot.http, channel).await {
            warn!("couldn't post the Hunger Games intro: {err}");
        }
    }
    let mut pending = TaskGuard::empty();
    let mut scatter_pictures = TaskGuard::empty();
    // The first round the next cannon message covers.
    let mut cannons_from = 0;
    let mut last_controls_msg: Option<MessageId> = None;
    let clear_controls = |msg: Option<MessageId>| {
        let http = bot.http.clone();
        async move {
            if let Some(id) = msg {
                let _ = Draft::new()
                    .components(Vec::new())
                    .edit(&http, channel, id)
                    .await;
            }
        }
    };
    while let Some(kind) = game.next_kind() {
        if let Some(stopper) = running.ended_by() {
            clear_controls(last_controls_msg.take()).await;
            let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                .send(&bot.http, channel)
                .await;
            return;
        }
        clear_controls(last_controls_msg.take()).await;
        let mut writing = pending.take().unwrap_or_else(|| write(&game, kind));
        let written = {
            let _typing = start_typing(&bot.http, channel);
            tokio::select! {
                () = bot.shutdown.cancelled() => {
                    writing.abort();
                    return;
                }
                () = running.ended.cancelled() => {
                    writing.abort();
                    let stopper = running.ended_by().unwrap_or(running.host.get());
                    let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                        .send(&bot.http, channel)
                        .await;
                    return;
                }
                written = &mut writing => written,
            }
        };
        let (round, mut drawn) = match written {
            Ok(Ok(written)) => written,
            Ok(Err(err)) => {
                warn!("couldn't write a Hunger Games round: {err:#}");
                called_off(bot, channel).await;
                return;
            }
            Err(err) => {
                warn!("the Hunger Games writer stopped: {err}");
                called_off(bot, channel).await;
                return;
            }
        };
        let index = game.rounds.len();
        let victory = round.victory.clone();
        if let Some(line) = round.gamemaker.clone() {
            let _typing = start_typing(&bot.http, channel);
            speak(line).await;
        }
        game.apply(round);
        // The voted prize was for this round's Octagon, if it was one.
        game.prize = None;
        let over = game.next_kind().is_none();

        // The map and the close-ups go with the round's last part, along with host controls
        // when another round will follow.
        let parts = ui::round(&game, index, &links);
        let count = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            let is_last = i + 1 == count;
            let pictures = if is_last {
                drawn
                    .map
                    .take()
                    .into_iter()
                    .chain(drawn.scenes.drain(..))
                    .collect()
            } else {
                Vec::new()
            };
            let controls = (is_last && !over).then(|| ui::round_controls(running.id));
            let posted_id = post_with_controls(bot, channel, part, pictures, controls).await;
            if is_last && !over {
                last_controls_msg = posted_id;
            }
        }
        if let Some(reason) = drawn.missing {
            no_picture(bot, channel, &told, reason).await;
        }
        if kind == Kind::Scatter
            && let Some(looks) = looks.clone()
            && let Some(prompt) = game.rounds[index].picture.clone()
        {
            let (ctx, arena, told) = (bot.clone(), places.clone(), told.clone());
            let (round, links) = (game.rounds[index].clone(), links.clone());
            let everyone = game.tributes.len();
            let weapons = game.weapons_drawn();
            scatter_pictures = TaskGuard::new(bot.tasks.spawn(async move {
                let looks = looks.get().await;
                let nothing = arena.len()..arena.len();
                let map = looks::prompt(&arena, looks, &weapons, &prompt, everyone, nothing);
                let mut all = vec![(map, pictures::MAP)];
                all.extend(close_ups(looks, &weapons, &round, &links, 0..0));
                let (drawn, missing) = draw_all(&ctx, easel, all).await;
                if !drawn.is_empty() {
                    let caption = "🗺️ The arena as the Games begin".to_string();
                    post(&ctx, easel.channel, caption, drawn).await;
                }
                if let Some(reason) = missing {
                    no_picture(&ctx, easel.channel, &told, reason).await;
                }
            }));
        }
        if over {
            // The fallen since the last cannons, the loser of the showdown among them.
            if cannons_from < game.rounds.len() {
                let title = "The last of the fallen";
                post_cannons(bot, channel, &game, cannons_from, title, &mut words).await;
            }
            // The victor's picture and `Play Again` button go with the message's last part.
            let parts = ui::victor(&game, victory.as_deref());
            let count = parts.len();
            for (i, part) in parts.into_iter().enumerate() {
                let is_last = i + 1 == count;
                let picture = if is_last { drawn.victor.take() } else { None };
                let controls = is_last.then(|| ui::replay_controls(running.id));
                post_with_controls(bot, channel, part, picture.into_iter().collect(), controls)
                    .await;
            }
            if let Some(line) = victory {
                speak(line).await;
            }
            let winner_indices = game.winners();
            let winners: Vec<u64> = winner_indices
                .iter()
                .map(|&i| game.tributes[i].id)
                .collect();
            let winner_names: Vec<String> = winner_indices
                .iter()
                .map(|&i| game.tributes[i].name.clone())
                .collect();
            let total_tributes = game.tributes.len();
            let rounds_count = game.rounds.len();
            let top_kills = winner_indices
                .iter()
                .map(|&i| game.tributes[i].kills)
                .sum::<u32>();
            info!(?winners, rounds = rounds_count, "Hunger Games ended");
            // For `/games leaderboard`.
            let (guild, finished, places) = (stage.guild.get(), game.clone(), links.clone());
            let saved = bot
                .db
                .call(move |conn| stats::record(conn, guild, channel.get(), &finished, &places))
                .await;
            match saved {
                Ok(()) => {
                    if !winner_names.is_empty() {
                        let summary = format!(
                            "{} won the Hunger Games ({total_tributes} tributes, {rounds_count} rounds, {top_kills} kills)",
                            winner_names.join(" & "),
                        );
                        bot.publish(BotEvent::GameFinished {
                            guild_id: stage.guild,
                            game: "Hunger Games",
                            summary,
                        });
                    }
                }
                Err(err) => warn!("couldn't save the Hunger Games stats: {err:#}"),
            }
            return;
        }
        if let Kind::Night(day) = kind {
            let title = format!("The fallen of day {day}");
            post_cannons(bot, channel, &game, cannons_from, &title, &mut words).await;
            cannons_from = game.rounds.len();
        }

        // Before an Octagon, the crowd votes for its prize for the first two thirds of the
        // wait, and she writes (and draws) it in the last third, taking longer if she needs
        // to (Cherry's call).
        if let Some(next @ Kind::Octagon(_)) = game.next_kind() {
            let voting = auto * 2 / 3;
            match prize_vote(bot, channel, running, game.rounds.len(), voting).await {
                Some(prize) => game.prize = Some(prize),
                None => {
                    if let Some(stopper) = running.ended_by() {
                        clear_controls(last_controls_msg.take()).await;
                        let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                            .send(&bot.http, channel)
                            .await;
                    }
                    return;
                }
            }
            pending = TaskGuard::new(write(&game, next));
            tokio::select! {
                () = bot.shutdown.cancelled() => return,
                () = running.ended.cancelled() => {
                    clear_controls(last_controls_msg.take()).await;
                    let stopper = running.ended_by().unwrap_or(running.host.get());
                    let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                        .send(&bot.http, channel)
                        .await;
                    return;
                }
                () = running.advance.notified() => {}
                () = tokio::time::sleep(auto - voting) => {}
            }
            if let Some(stopper) = running.ended_by() {
                clear_controls(last_controls_msg.take()).await;
                let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                    .send(&bot.http, channel)
                    .await;
                return;
            }
            continue;
        }
        // She writes (and draws) the next round while people read this one.
        if let Some(next) = game.next_kind() {
            pending = TaskGuard::new(write(&game, next));
        }
        tokio::select! {
            () = bot.shutdown.cancelled() => return,
            () = running.ended.cancelled() => {
                clear_controls(last_controls_msg.take()).await;
                let stopper = running.ended_by().unwrap_or(running.host.get());
                let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                    .send(&bot.http, channel)
                    .await;
                return;
            }
            () = running.advance.notified() => {}
            () = tokio::time::sleep(auto) => {}
        }
        if let Some(stopper) = running.ended_by() {
            clear_controls(last_controls_msg.take()).await;
            let _ = text(format!("🛑 <@{stopper}> ended the Hunger Games early."))
                .send(&bot.http, channel)
                .await;
            return;
        }
    }
    // Keep `scatter_pictures` alive until `play` exits; dropping it aborts any in-flight draw.
    drop(scatter_pictures);
}

/// Runs the vote for the coming Octagon's prize for `open`, with a countdown, then shows
/// what won and returns it. `None` when the bot is shutting down.
async fn prize_vote(
    bot: &BotCtx,
    channel: ChannelId,
    running: &Running,
    round: usize,
    open: Duration,
) -> Option<Reward> {
    let closes_at = Utc::now().timestamp() + open.as_secs() as i64;
    let vote = Vote {
        round,
        closes_at,
        ballots: HashMap::new(),
    };
    let (content, components) = ui::prize_vote(running.id, round, &vote.counts(), closes_at);
    *running.vote.lock().await = Some(vote);
    let posted = text(content)
        .components(components)
        .send(&bot.http, channel)
        .await;
    if let Err(err) = &posted {
        warn!("couldn't post the Octagon prize vote: {err}");
    }
    tokio::select! {
        () = bot.shutdown.cancelled() => {
            *running.vote.lock().await = None;
            return None;
        }
        () = running.ended.cancelled() => {
            *running.vote.lock().await = None;
            if let Ok(message) = posted {
                let _ = Draft::new()
                    .components(Vec::new())
                    .edit(&bot.http, channel, message.id)
                    .await;
            }
            return None;
        }
        () = tokio::time::sleep(open) => {}
    }
    let mut slot = running.vote.lock().await;
    let counts = slot.take().map(|v| v.counts()).unwrap_or_default();
    let (won, random) = winner(&counts);
    info!(prize = won.name(), random, "Octagon prize voted");
    if let Ok(message) = posted {
        let closed = Draft::new()
            .content(ui::prize_chosen(won, &counts, random))
            .components(Vec::new())
            .allowed_mentions(no_pings());
        if let Err(err) = closed.edit(&bot.http, channel, message.id).await {
            warn!("couldn't close the Octagon prize vote: {err}");
        }
    }
    drop(slot);
    Some(won)
}

/// What to draw for each close-up she picked (see [`looks::scene`]), zoomed in on the place
/// its event's text names. The places in `burning` close off this round. In an Octagon
/// round the fights in the cage are left out, since the round's own picture shows them:
/// a close-up there drew everyone in the cage, even those far off in the arena (Cherry saw
/// it).
fn close_ups(
    looks: &looks::Looks,
    weapons: &[Option<String>],
    round: &Round,
    links: &[Place],
    burning: Range<usize>,
) -> Vec<(String, &'static str)> {
    let night = matches!(round.kind, Kind::Night(_));
    round
        .events
        .iter()
        .filter_map(|event| {
            let picture = event.picture.as_deref()?;
            let zone = ui::first_place(&event.text, links)
                .and_then(|id| links.iter().position(|(_, place)| *place == id));
            let in_cage = zone.is_none()
                && game::tags_in(&event.text)
                    .iter()
                    .any(|i| round.entrants.contains(i));
            if in_cage {
                return None;
            }
            let fire = zone.is_some_and(|i| burning.contains(&i));
            let prompt = looks::scene(looks, weapons, picture, zone, fire, night);
            Some((prompt, pictures::SCENE))
        })
        .collect()
}

/// Draws each prompt in its style, side by side, and returns the pictures in order, with
/// why one couldn't be drawn, when one couldn't. Uses a [`JoinSet`] so dropping or aborting
/// this future cancels any in-flight drawing tasks right away.
async fn draw_all(
    ctx: &BotCtx,
    easel: Easel,
    prompts: Vec<(String, &'static str)>,
) -> (Vec<ModelImage>, Option<&'static str>) {
    let total = prompts.len();
    let mut set = JoinSet::new();
    for (index, (prompt, style)) in prompts.into_iter().enumerate() {
        let ctx = ctx.clone();
        set.spawn(async move { (index, pictures::draw(&ctx, easel, &prompt, style).await) });
    }
    let mut results: Vec<Option<std::result::Result<ModelImage, &'static str>>> =
        (0..total).map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        if let Ok((index, result)) = joined {
            results[index] = Some(result);
        }
    }
    let (mut drawn, mut missing) = (Vec::new(), None);
    for result in results {
        match result {
            Some(Ok(picture)) => drawn.push(picture),
            Some(Err(reason)) => missing = missing.or(Some(reason)),
            None => missing = missing.or(Some("the drawing failed")),
        }
    }
    (drawn, missing)
}

/// The pictures that go with a round, when pictures are on.
#[derive(Default)]
struct Pictures {
    /// The map, posted with the round.
    map: Option<ModelImage>,
    /// Each event up close, in order, posted with the map.
    scenes: Vec<ModelImage>,
    /// After the showdown, the victor, posted with the victor message.
    victor: Option<ModelImage>,
    /// Why a picture couldn't be drawn, when one couldn't.
    missing: Option<&'static str>,
}

/// Tells the channel why a picture is missing, the first time one is in a game.
async fn no_picture(bot: &BotCtx, channel: ChannelId, told: &AtomicBool, reason: &str) {
    if told.swap(true, Ordering::Relaxed) {
        return;
    }
    let line = format!("-# 🗺️ No picture this time: {reason}.");
    post(bot, channel, line, Vec::new()).await;
}

/// Posts one message of the game, with its pictures. If Discord won't take them together,
/// the text goes on its own and each picture after it, so one bad picture loses only itself.
async fn post(bot: &BotCtx, channel: ChannelId, content: String, pictures: Vec<ModelImage>) {
    let _ = post_with_controls(bot, channel, content, pictures, None).await;
}

async fn post_with_controls(
    bot: &BotCtx,
    channel: ChannelId,
    content: String,
    pictures: Vec<ModelImage>,
    controls: Option<Vec<twilight_model::channel::message::component::Component>>,
) -> Option<MessageId> {
    let attach = |message: Draft, n: usize, picture: &ModelImage| {
        let name = pictures::file_name(picture, n);
        message.file(name, (*picture.data).clone())
    };
    if !pictures.is_empty() {
        let mut message = text(content.clone());
        if let Some(rows) = &controls {
            message = message.components(rows.clone());
        }
        for (i, picture) in pictures.iter().enumerate() {
            message = attach(message, i + 1, picture);
        }
        match message.send(&bot.http, channel).await {
            Ok(sent) => return Some(sent.id),
            Err(err) => warn!("couldn't post a Hunger Games message with its pictures: {err}"),
        }
    }
    let mut base = text(content);
    if let Some(rows) = controls {
        base = base.components(rows);
    }
    let posted_id = match base.send(&bot.http, channel).await {
        Ok(sent) => Some(sent.id),
        Err(err) => {
            warn!("couldn't post a Hunger Games message: {err}");
            None
        }
    };
    for (i, picture) in pictures.iter().enumerate() {
        let message = attach(Draft::new(), i + 1, picture);
        if let Err(err) = message.send(&bot.http, channel).await {
            warn!("couldn't post a Hunger Games picture: {err}");
        }
    }
    posted_id
}

/// Where the game is played.
struct Stage {
    guild: GuildId,
    channel: ChannelId,
    /// The Reaping message.
    lobby: MessageId,
    /// How good the pictures are (see `pictures::Easel`).
    quality: &'static str,
    victor_quality: &'static str,
}

/// What Vivy gets for writing each round, besides the game.
struct Writing {
    provider: Arc<dyn ChatProvider>,
    /// The arena's places.
    arena: Vec<String>,
    /// What each place is like (see `areas.rs`).
    areas: Arc<Vec<Option<String>>>,
    /// The arena's places with their channel IDs, to show them as links.
    links: Vec<Place>,
    /// Her notes about each tribute, in the game's order.
    notes: Arc<Vec<Option<String>>>,
    /// How each tribute looks, being described, when pictures are on: then she writes
    /// picture prompts, and they're drawn.
    looks: Option<looks::Shared>,
}

/// Aborts a spawned task when dropped, unless taken out first.
struct TaskGuard<T>(Option<JoinHandle<T>>);

impl<T> TaskGuard<T> {
    fn empty() -> Self {
        Self(None)
    }

    fn new(task: JoinHandle<T>) -> Self {
        Self(Some(task))
    }

    fn take(&mut self) -> Option<JoinHandle<T>> {
        self.0.take()
    }
}

impl<T> Drop for TaskGuard<T> {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// Aborts the shared `looks` task when the game exits.
struct LooksGuard(Option<looks::Shared>);

impl Drop for LooksGuard {
    fn drop(&mut self) {
        if let Some(looks) = &self.0 {
            looks.abort();
        }
    }
}

/// Something a background task is still working out, like the last words, then what it
/// found. Dropping it while still working aborts the task.
enum Later<T> {
    Working(JoinHandle<T>),
    Done(T),
}

impl<T> Drop for Later<T> {
    fn drop(&mut self) {
        if let Later::Working(task) = self {
            task.abort();
        }
    }
}

impl<T: Default> Later<T> {
    /// What the task found, waiting for it the first time. A task that failed found nothing.
    async fn get(&mut self) -> &T {
        if let Later::Working(task) = self {
            let found = task.await.unwrap_or_default();
            *self = Later::Done(found);
        }
        match self {
            Later::Done(found) => found,
            Later::Working(_) => unreachable!("just finished"),
        }
    }
}

/// Posts the cannons for everyone who fell in the rounds from `from` on, with their kills
/// and last words.
async fn post_cannons(
    bot: &BotCtx,
    channel: ChannelId,
    game: &Game,
    from: usize,
    title: &str,
    words: &mut Later<HashMap<u64, LastWords>>,
) {
    let words = words.get().await;
    let fallen: Vec<(u64, u32, Option<LastWords>)> = game
        .fallen_since(from)
        .iter()
        .map(|t| (t.id, t.kills, words.get(&t.id).cloned()))
        .collect();
    for part in ui::cannons(title, &fallen) {
        if let Err(err) = text(part).send(&bot.http, channel).await {
            warn!("couldn't post the Hunger Games cannons: {err}");
        }
    }
}

/// A game message: plain text that pings nobody, even when a name or her text has an
/// @everyone or a mention in it.
fn text(content: String) -> Draft {
    Draft::new().content(content).allowed_mentions(no_pings())
}

async fn called_off(bot: &BotCtx, channel: ChannelId) {
    let text = "📡 The arena's cameras broke down, so these Games are called off. Sorry! Try again in a bit.";
    if let Err(err) = Draft::new().content(text).send(&bot.http, channel).await {
        warn!("couldn't call off the Hunger Games: {err}");
    }
}

/// Turns the user select menu's `values` and optional `resolved` data into `(id, name)`
/// pairs, leaving out bots and capping at `max`. Clearing all picks sends `values: []` and
/// `resolved: None`, which returns an empty list so `lobby.picked` clears cleanly.
fn resolved_picks(
    values: &[String],
    resolved: Option<&InteractionDataResolved>,
    max: usize,
) -> Vec<(u64, String)> {
    values
        .iter()
        .filter_map(|id| id.parse::<u64>().ok().filter(|&id| id > 0))
        .map(UserId::new)
        .filter(|id| {
            !resolved
                .and_then(|r| r.users.get(id))
                .is_some_and(|u| u.bot)
        })
        .map(|id| {
            let name = resolved
                .and_then(|r| r.members.get(&id).and_then(|m| m.nick.clone()))
                .or_else(|| {
                    resolved
                        .and_then(|r| r.users.get(&id))
                        .map(|u| display_name(u).to_string())
                })
                .unwrap_or_else(|| format!("Tribute {id}"));
            (id.get(), name)
        })
        .take(max)
        .collect()
}

/// Starts a fresh Hunger Games Reaping in `interaction.channel_id` from `🔁 Play Again`.
async fn start_replay(bot: &BotCtx, interaction: &ComponentInteraction) -> Result<()> {
    let Some(guild) = interaction.guild_id else {
        return Err(user_error("The Hunger Games only work in a server."));
    };
    let channel = interaction.channel_id;
    let crate::features::games::Settings {
        who_said_it,
        hunger_games: settings,
        ..
    } = bot.config.feature("games")?;
    let quote_rules = who_said_it.quote_rules();
    let provider = bot
        .ai
        .provider(settings.provider)
        .or_else(|| bot.ai.chat())
        .ok_or_else(|| {
            user_error("The Hunger Games need an AI model to write them, and none is set up.")
        })?;
    let (sources, arena) = arena(bot, guild, channel)?;

    let max = settings.max_tributes.clamp(2, MOST_TRIBUTES);
    let closes_at = Utc::now().timestamp() + settings.lobby_minutes.max(1) as i64 * 60;
    let extras = LAST_EXTRAS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&channel)
        .copied()
        .unwrap_or_default();
    let running = Arc::new(Running {
        id: fastrand::u32(..),
        host: interaction.user.id,
        max,
        closes_at,
        lobby: Mutex::new(Lobby {
            picked: Vec::new(),
            volunteers: Vec::new(),
            state: State::Open,
            extras,
        }),
        wake: Notify::new(),
        advance: Notify::new(),
        ended: CancellationToken::new(),
        ended_by: Mutex::new(None),
        vote: AsyncMutex::new(None),
    });
    {
        let mut games = GAMES.lock().unwrap();
        if games.contains_key(&channel) {
            return Err(user_error(
                "A Hunger Games is already running in this channel.",
            ));
        }
        games.insert(channel, running.clone());
    }
    let leave = Leave(channel);

    // Strip the Play Again button from the previous victor message so it can't be double-clicked.
    interaction
        .create_response(
            bot,
            Response::UpdateMessage(Draft::new().components(Vec::new())),
        )
        .await?;

    let (embed, components) = ui::lobby(
        running.id,
        running.host.get(),
        &[],
        &[],
        max,
        closes_at,
        extras,
    );
    let lobby_message = Draft::new()
        .embed(embed)
        .components(components)
        .send(&bot.http, channel)
        .await?;
    info!(max, "Hunger Games Reaping reopened via Play Again");

    let bot = bot.clone();
    bot.tasks.clone().spawn(async move {
        let setup = Setup {
            guild,
            channel,
            provider,
            arena,
            sources,
            quote_rules,
        };
        run(&bot, setup, &running, lobby_message, &settings).await;
        drop(leave);
    });
    Ok(())
}

/// A press in the Reaping or an Octagon prize vote.
pub async fn on_component(
    bot: &BotCtx,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some((id, action)) = ui::parse_id(action) else {
        return Ok(());
    };
    if action == ui::Action::Replay {
        return start_replay(bot, interaction).await;
    }
    if action == ui::Action::CancelKeep {
        return interaction
            .create_response(
                bot,
                Response::UpdateMessage(
                    Draft::new()
                        .content("Reaping stays open!")
                        .components(Vec::new()),
                ),
            )
            .await;
    }
    if action == ui::Action::EndKeep {
        return interaction
            .create_response(
                bot,
                Response::UpdateMessage(
                    Draft::new()
                        .content("The Games continue!")
                        .components(Vec::new()),
                ),
            )
            .await;
    }
    let running = GAMES
        .lock()
        .unwrap()
        .get(&interaction.channel_id)
        .cloned()
        .filter(|r| r.id == id);
    let Some(running) = running else {
        return tell(bot, interaction, "These Games are over.").await;
    };
    let user = interaction.user.id;
    let in_charge = user == running.host || bot.can_admin(user);

    // 2-step confirmation for Cancel in Reaping.
    if action == ui::Action::Cancel {
        if !in_charge {
            return tell(
                bot,
                interaction,
                "Only the host can start or cancel the Games.",
            )
            .await;
        }
        if running.lobby.lock().unwrap().state != State::Open {
            return tell(bot, interaction, "The Reaping is over.").await;
        }
        return interaction
            .create_response(
                bot,
                Response::Message(ui::cancel_confirm_card(id, interaction.message.id.get())),
            )
            .await;
    }
    if let ui::Action::CancelConfirm(lobby_msg_id) = action {
        if !in_charge {
            return interaction
                .create_response(
                    bot,
                    Response::UpdateMessage(
                        Draft::new()
                            .content("Only the host or an admin can cancel the Games.")
                            .components(Vec::new()),
                    ),
                )
                .await;
        }
        let (reply, wake) = running.apply_lobby(ui::Action::Cancel, user, in_charge, None, None);
        if wake {
            running.wake.notify_one();
        }
        match reply {
            LobbyReply::Update(message) => {
                interaction
                    .create_response(
                        bot,
                        Response::UpdateMessage(
                            Draft::new()
                                .content("🛑 Cancelled the Hunger Games Reaping.")
                                .components(Vec::new()),
                        ),
                    )
                    .await?;
                let _ = message
                    .edit(
                        &bot.http,
                        interaction.channel_id,
                        MessageId::new(lobby_msg_id),
                    )
                    .await;
            }
            LobbyReply::Tell(text) => {
                interaction
                    .create_response(
                        bot,
                        Response::UpdateMessage(Draft::new().content(text).components(Vec::new())),
                    )
                    .await?;
            }
        }
        return Ok(());
    }

    // Host/admin active-round controls (`Next Round` and 2-step `End Game`).
    if action == ui::Action::NextRound {
        if !in_charge {
            return tell(
                bot,
                interaction,
                "Only the host or an admin can advance or end the Games.",
            )
            .await;
        }
        running.advance.notify_one();
        interaction
            .create_response(
                bot,
                Response::UpdateMessage(Draft::new().components(Vec::new())),
            )
            .await?;
        return Ok(());
    }
    if action == ui::Action::EndGame {
        if !in_charge {
            return tell(
                bot,
                interaction,
                "Only the host or an admin can advance or end the Games.",
            )
            .await;
        }
        return interaction
            .create_response(
                bot,
                Response::Message(ui::end_confirm_card(id, interaction.message.id.get())),
            )
            .await;
    }
    if let ui::Action::EndConfirm(round_msg_id) = action {
        if !in_charge {
            return interaction
                .create_response(
                    bot,
                    Response::UpdateMessage(
                        Draft::new()
                            .content("Only the host or an admin can end the Games.")
                            .components(Vec::new()),
                    ),
                )
                .await;
        }
        running.request_end(user.get());
        interaction
            .create_response(
                bot,
                Response::UpdateMessage(
                    Draft::new()
                        .content("🛑 Ending the Hunger Games…")
                        .components(Vec::new()),
                ),
            )
            .await?;
        let _ = Draft::new()
            .components(Vec::new())
            .edit(
                &bot.http,
                interaction.channel_id,
                MessageId::new(round_msg_id),
            )
            .await;
        return Ok(());
    }

    // A vote for the Octagon's prize, during the game.
    if let ui::Action::Prize(round, reward) = action {
        let mut slot = running.vote.lock().await;
        let shown = slot
            .as_mut()
            .filter(|vote| vote.round == round)
            .map(|vote| {
                vote.ballots.insert(user.get(), reward);
                ui::prize_vote(running.id, vote.round, &vote.counts(), vote.closes_at)
            });
        let Some((content, components)) = shown else {
            drop(slot);
            return tell(bot, interaction, "This vote is over.").await;
        };
        let message = Draft::new()
            .content(content)
            .components(components)
            .allowed_mentions(no_pings());
        interaction
            .create_response(bot, Response::UpdateMessage(message))
            .await?;
        return Ok(());
    }

    let volunteer_name = (action == ui::Action::Volunteer).then(|| {
        let nick = interaction.member.as_ref().and_then(|m| m.nick.as_deref());
        member_name(nick, &interaction.user).to_string()
    });
    let picked = (action == ui::Action::Pick).then(|| {
        resolved_picks(
            &interaction.values,
            interaction.resolved.as_ref(),
            running.max,
        )
    });
    let (reply, wake) = running.apply_lobby(action, user, in_charge, volunteer_name, picked);
    if wake {
        running.wake.notify_one();
    }
    match reply {
        LobbyReply::Update(message) => {
            interaction
                .create_response(bot, Response::UpdateMessage(*message))
                .await?;
        }
        LobbyReply::Tell(text) => {
            tell(bot, interaction, text).await?;
        }
    }
    Ok(())
}

/// Answers a press with a note only the presser sees.
async fn tell(bot: &BotCtx, interaction: &ComponentInteraction, text: &str) -> Result<()> {
    let message = Draft::new().content(text).ephemeral();
    interaction
        .create_response(bot, Response::Message(message))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::games::hunger_games::game::Event;

    #[test]
    fn octagon_close_ups_leave_the_cage_out() {
        let event = |text: &str| Event {
            text: text.to_string(),
            deaths: Vec::new(),
            finds: Vec::new(),
            allies: Vec::new(),
            leaves: Vec::new(),
            picture: Some("{T1} acts.".to_string()),
        };
        let round = Round {
            kind: Kind::Octagon(2),
            gamemaker: None,
            events: vec![
                event("{T1} beats {T2} with a trap."),
                event("From the edge of #general, {T3} watches."),
                event("{T4} naps."),
            ],
            victory: None,
            picture: None,
            entrants: vec![0, 1],
            champion: Some(0),
            reward: Some(Reward::Hunt),
            theme: None,
        };
        let links = vec![("general".to_string(), 7)];
        let drawn = close_ups(&looks::Looks::default(), &[], &round, &links, 0..0);
        assert_eq!(drawn.len(), 2);
        assert!(drawn.iter().all(|(_, style)| *style == pictures::SCENE));
    }

    #[test]
    fn the_most_votes_win() {
        let mut vote = Vote {
            round: 1,
            closes_at: 0,
            ballots: HashMap::new(),
        };
        vote.ballots.insert(1, Reward::Hunt);
        vote.ballots.insert(2, Reward::Hunt);
        vote.ballots.insert(3, Reward::Armour);
        // Changing your mind replaces your vote.
        vote.ballots.insert(3, Reward::Hunt);
        let counts = vote.counts();
        assert_eq!(
            counts,
            vec![(Reward::Weapon, 0), (Reward::Armour, 0), (Reward::Hunt, 3)]
        );
        assert_eq!(winner(&counts), (Reward::Hunt, false));
        // A tie, or nobody voting, comes to chance.
        let tie = [(Reward::Weapon, 2), (Reward::Armour, 2), (Reward::Hunt, 1)];
        let (won, random) = winner(&tie);
        assert!(random && won != Reward::Hunt);
        assert!(winner(&[(Reward::Weapon, 0), (Reward::Armour, 0), (Reward::Hunt, 0)]).1);
    }

    fn test_running(picked: Vec<(u64, String)>) -> Running {
        Running {
            id: 7,
            host: UserId::new(1),
            max: 24,
            closes_at: 1_700_000_000,
            lobby: Mutex::new(Lobby {
                picked,
                volunteers: Vec::new(),
                state: State::Open,
                extras: ui::Extras::default(),
            }),
            wake: Notify::new(),
            advance: Notify::new(),
            ended: CancellationToken::new(),
            ended_by: Mutex::new(None),
            vote: AsyncMutex::new(None),
        }
    }

    #[test]
    fn closed_lobby_rejects_concurrent_actions_and_never_restores_buttons() {
        let running = test_running(vec![(1, "Moss".into()), (2, "Ash".into())]);
        let (reply, wake) =
            running.apply_lobby(ui::Action::Start, UserId::new(1), true, None, None);
        assert!(wake);
        assert!(matches!(reply, LobbyReply::Update(_)));

        // Every subsequent Reaping action sees the closed state and cannot restore live buttons.
        for (action, in_charge) in [
            (ui::Action::Volunteer, false),
            (ui::Action::Memories, true),
            (ui::Action::Pictures, true),
            (ui::Action::Teams, true),
            (ui::Action::Pick, true),
            (ui::Action::Start, true),
            (ui::Action::Cancel, true),
        ] {
            let (reply, wake) = running.apply_lobby(
                action,
                UserId::new(3),
                in_charge,
                Some("Fern".into()),
                Some(Vec::new()),
            );
            assert!(!wake);
            assert!(matches!(reply, LobbyReply::Tell("The Reaping is over.")));
        }
        let lobby = running.lobby.lock().unwrap();
        assert_eq!(lobby.state, State::Started);
        assert_eq!(lobby.picked.len(), 2);
        assert!(lobby.volunteers.is_empty());
        assert_eq!(lobby.extras, ui::Extras::default());
    }

    #[test]
    fn clearing_all_picks_with_none_resolved_clears_lobby() {
        let running = test_running(vec![(1, "Moss".into()), (2, "Ash".into())]);
        let picked = resolved_picks(&[], None, running.max);
        assert!(picked.is_empty());
        let (reply, wake) =
            running.apply_lobby(ui::Action::Pick, UserId::new(1), true, None, Some(picked));
        assert!(!wake);
        assert!(matches!(reply, LobbyReply::Update(_)));
        assert!(running.lobby.lock().unwrap().picked.is_empty());
    }

    #[tokio::test]
    async fn prize_vote_rejects_stale_round_and_blocks_after_close() {
        let running = test_running(Vec::new());
        *running.vote.lock().await = Some(Vote {
            round: 3,
            closes_at: 1_700_000_000,
            ballots: HashMap::new(),
        });

        // A button from an earlier Octagon (round 1) does not affect round 3's vote.
        {
            let mut slot = running.vote.lock().await;
            let stale = slot.as_mut().filter(|v| v.round == 1);
            assert!(stale.is_none());
            let current = slot.as_mut().filter(|v| v.round == 3).unwrap();
            current.ballots.insert(10, Reward::Armour);
        }

        // Closing takes the vote under the same async mutex; any press after sees None.
        let closed = running.vote.lock().await.take().unwrap();
        assert_eq!(closed.ballots.get(&10), Some(&Reward::Armour));
        assert!(running.vote.lock().await.is_none());
    }

    #[tokio::test]
    async fn task_guards_and_join_set_abort_on_drop() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let scatter_dropped = Arc::new(AtomicBool::new(false));
        let words_dropped = Arc::new(AtomicBool::new(false));
        let looks_dropped = Arc::new(AtomicBool::new(false));
        let draw_dropped = Arc::new(AtomicBool::new(false));

        let scatter_flag = Flag(scatter_dropped.clone());
        let words_flag = Flag(words_dropped.clone());
        let looks_flag = Flag(looks_dropped.clone());
        let draw_flag = Flag(draw_dropped.clone());

        let scatter = TaskGuard::new(tokio::spawn(async move {
            let _flag = scatter_flag;
            std::future::pending::<()>().await;
        }));
        let words: Later<HashMap<u64, LastWords>> = Later::Working(tokio::spawn(async move {
            let _flag = words_flag;
            std::future::pending().await
        }));
        let looks = looks::Shared::new(tokio::spawn(async move {
            let _flag = looks_flag;
            std::future::pending().await
        }));
        let looks_guard = LooksGuard(Some(looks));
        let mut draw_set = JoinSet::new();
        draw_set.spawn(async move {
            let _flag = draw_flag;
            std::future::pending::<()>().await;
        });

        // Yield once so all tasks start polling before we drop their guards.
        tokio::task::yield_now().await;
        drop((scatter, words, looks_guard, draw_set));
        // Give the runtime a few polls to drop the aborted futures.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(scatter_dropped.load(Ordering::SeqCst));
        assert!(words_dropped.load(Ordering::SeqCst));
        assert!(looks_dropped.load(Ordering::SeqCst));
        assert!(draw_dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn end_game_cancels_in_flight_select() {
        let running = Arc::new(test_running(vec![(1, "Moss".into()), (2, "Ash".into())]));
        let trigger = running.clone();
        let stopper_task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            trigger.request_end(42);
        });

        let aborted = tokio::select! {
            () = running.ended.cancelled() => true,
            () = std::future::pending::<()>() => false,
        };
        stopper_task.await.unwrap();
        assert!(aborted);
        assert_eq!(running.ended_by(), Some(42));
    }
}
