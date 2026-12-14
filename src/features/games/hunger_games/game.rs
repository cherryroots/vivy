//! The rules of a Hunger Games, with no Discord or AI in it, so the tests can play a whole
//! game in a few lines.
//!
//! Vivy writes every round (see `writer.rs`), and this file decides whether what she wrote
//! can happen: every living tribute is in exactly one event, only the living die, and about
//! as many die as the pacing asks for. A round that passes is applied: the dead are marked,
//! the killers get their kills, weapons change hands and alliances form and break.
//!
//! In what she writes, tributes are tags like `T3` (the third tribute), never names, so a
//! name can't be misspelled or mixed up. `{T3}` in an event's text becomes the name when
//! it's shown.

use std::ops::Range;

use serde::Deserialize;

/// Someone in the arena.
#[derive(Debug, Clone, PartialEq)]
pub struct Tribute {
    pub id: u64,
    pub name: String,
    pub kills: u32,
    /// The round they died in (0 is the first), or `None` while alive.
    pub died_in: Option<usize>,
    /// The weapon they carry, or `None` while unarmed. A new find replaces it, and the dead
    /// keep theirs, so Vivy knows what there is to loot.
    pub weapon: Option<String>,
    /// Their alliance, or `None` on their own: allies share a number.
    pub team: Option<u32>,
    /// How bold they are, 0 to 99, rolled when the game starts and never shown: the bold
    /// step into the Octagon, the cowards hang back. Kills add to it (see [`Game::entrants`]).
    pub nerve: u32,
    /// In a team Games, their teammate (an index into the tributes): they never hurt each
    /// other and win together. `None` in a solo Games, or for the odd one out.
    pub partner: Option<usize>,
}

impl Tribute {
    pub fn alive(&self) -> bool {
        self.died_in.is_none()
    }
}

/// What kind of round it is. Days and nights are numbered from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The first round: everyone starts in a ring around the Octagon in the middle and runs
    /// for the zones, unarmed.
    Scatter,
    Day(u32),
    Night(u32),
    /// After a day, at most twice a game (see [`Game::octagon_due`]): the bold fight
    /// one-on-one in the Octagon in the middle for a prize, until one champion is left.
    Octagon(u32),
}

impl Kind {
    /// Whether Vivy says a Gamemaker line before this round: when the Games open and when
    /// the Octagon opens (and for the showdown, see [`Game::announced`]).
    pub fn announced(self) -> bool {
        matches!(self, Kind::Scatter | Kind::Octagon(_))
    }
}

/// The last two sides' rounds (see [`Game::endgame`]): days and nights as usual in the
/// shrinking arena, until the fire drives them together. There's no final showdown in the
/// Octagon anymore (Cherry found the wandering more fun).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endgame {
    /// Nothing is forced: they may find each other and settle it, or not yet (one hunting
    /// the other, near misses, quiet moments), and one more place burns.
    Wander,
    /// The fire leaves them one place, or they've wandered long enough: they meet, and
    /// one side falls.
    Showdown,
}

/// Someone dying in an event: who (index into the tributes), and who killed them, if
/// anyone did.
#[derive(Debug, Clone, PartialEq)]
pub struct Death {
    pub victim: usize,
    pub by: Option<usize>,
}

/// One thing that happens to one or more tributes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Event {
    /// The text, with `{T1}`-style tags where names go.
    pub text: String,
    pub deaths: Vec<Death>,
    /// Weapons found, stolen or looted from the dead: who, and what.
    pub finds: Vec<(usize, String)>,
    /// Who teams up in this event: they share an alliance from now on.
    pub allies: Vec<usize>,
    /// Who leaves their alliance in this event.
    pub leaves: Vec<usize>,
    /// A close-up of this event alone, when pictures are on: what to draw, with tags.
    pub picture: Option<String>,
}

/// What the champion of an Octagon wins, as the crowd votes before it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reward {
    /// The deadliest weapon in the arena: whoever carries it wins nearly every fight, and
    /// it can be looted.
    Weapon,
    /// The champion can't die in the next two rounds (not counting the showdown).
    Armour,
    /// The champion tracks someone down and kills them in the next round.
    Hunt,
}

impl Reward {
    pub const ALL: [Reward; 3] = [Reward::Weapon, Reward::Armour, Reward::Hunt];

    /// Its name in buttons and messages.
    pub fn name(self) -> &'static str {
        match self {
            Reward::Weapon => "Legendary weapon",
            Reward::Armour => "Golden armour",
            Reward::Hunt => "The hunt",
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            Reward::Weapon => "⚔️",
            Reward::Armour => "🛡️",
            Reward::Hunt => "🐺",
        }
    }

    /// What it does, in a few words for people.
    pub fn blurb(self) -> &'static str {
        match self {
            Reward::Weapon => "the deadliest weapon in the arena, wins nearly every fight",
            Reward::Armour => "can't die for the next two rounds",
            Reward::Hunt => "hunts someone down and kills them the next round",
        }
    }
}

/// How many rounds after the Octagon its golden armour lasts.
const ARMOUR_ROUNDS: usize = 2;

/// A grudge from earlier Games in this server: `killer` killed `victim` `times` times
/// before. Both are indexes into this game's tributes.
#[derive(Debug, Clone, PartialEq)]
pub struct Grudge {
    pub killer: usize,
    pub victim: usize,
    pub times: u32,
    /// How the last of those kills happened, or `None` when it's from before kills kept it.
    pub last: Option<Blow>,
}

/// How a kill happened, as remembered for grudges: so revenge can call back to it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Blow {
    /// The killer's weapon, or `None` for their bare hands (or a trap, a rock).
    pub weapon: Option<String>,
    /// The channel it happened in, when the event names one of the arena's places.
    pub place: Option<u64>,
    /// Whether it happened in the Octagon, in one of its rounds.
    pub octagon: bool,
}

/// One pair from earlier Games: (killer's user ID, victim's user ID, how many times, how
/// the last time happened).
pub type PastKills = (u64, u64, u32, Option<Blow>);

/// A kill in a game, for saving: indexes into its tributes, and where it is in the rounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Kill {
    pub killer: usize,
    pub victim: usize,
    pub round: usize,
    pub event: usize,
    /// What the killer carried coming into the event, or else what they found in it.
    pub weapon: Option<String>,
}

impl Grudge {
    /// "once", "twice" or "3 times".
    pub fn how_often(&self) -> String {
        match self.times {
            1 => "once".to_string(),
            2 => "twice".to_string(),
            n => format!("{n} times"),
        }
    }
}

/// A round as it's played.
#[derive(Debug, Clone, PartialEq)]
pub struct Round {
    pub kind: Kind,
    /// Vivy's Gamemaker line before the events (see [`Kind::announced`]).
    pub gamemaker: Option<String>,
    pub events: Vec<Event>,
    /// In the showdown, what she says to the winner.
    pub victory: Option<String>,
    /// What to draw on the arena map for this round, when she was asked to.
    pub picture: Option<String>,
    /// In an Octagon round, who stepped in (indexes), who won it, and what they won.
    pub entrants: Vec<usize>,
    pub champion: Option<usize>,
    pub reward: Option<Reward>,
    /// In the Scatter, the theme she picks for the game (see [`Theme`]).
    pub theme: Option<Theme>,
}

/// The game's theme, which Vivy picks as she writes the Scatter and is reminded of every
/// round, so her Gamemaker lines and some events tie the game together. A light theme,
/// not a plot (Cherry's call): the code decides the deaths and the Octagon, so a planned
/// story would keep breaking.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Theme {
    /// The season's name, like "The Static Season".
    pub name: String,
    /// One quirk of this arena that everyone knows about: a storm, a sponsor, a rule.
    #[serde(default)]
    pub twist: String,
    /// What she means to spring on them once, later on. The tributes don't know.
    #[serde(default)]
    pub surprise: String,
}

/// The longest a theme's name may be, in characters, and its twist or surprise.
const MAX_THEME_NAME: usize = 60;
const MAX_THEME_PART: usize = 300;

/// A round as Vivy writes it: JSON, with tributes as tags.
#[derive(Debug, Deserialize)]
pub struct Written {
    #[serde(default)]
    pub gamemaker: Option<String>,
    pub events: Vec<WrittenEvent>,
    #[serde(default)]
    pub victory: Option<String>,
    #[serde(default)]
    pub picture: Option<String>,
    #[serde(default)]
    pub champion: Option<String>,
    #[serde(default)]
    pub theme: Option<Theme>,
}

#[derive(Debug, Default, Deserialize)]
pub struct WrittenEvent {
    pub text: String,
    pub tributes: Vec<String>,
    #[serde(default)]
    pub deaths: Vec<WrittenDeath>,
    #[serde(default)]
    pub finds: Vec<WrittenFind>,
    #[serde(default)]
    pub allies: Vec<String>,
    #[serde(default)]
    pub leaves: Vec<String>,
    #[serde(default)]
    pub picture: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WrittenFind {
    pub tribute: String,
    pub weapon: String,
}

#[derive(Debug, Deserialize)]
pub struct WrittenDeath {
    pub tribute: String,
    #[serde(default)]
    pub by: Option<String>,
}

/// The longest an event's text may be, in characters.
const MAX_EVENT: usize = 400;
/// The most tributes in one event.
const MAX_IN_EVENT: usize = 6;
/// The longest a weapon's name may be, in characters.
const MAX_WEAPON: usize = 60;
/// The nerve it takes to step into the Octagon.
const BRAVE: u32 = 60;
/// How much nerve each kill adds.
const KILL_NERVE: u32 = 15;
/// The fewest alive for the Octagon to open: two to fight and someone to watch.
const OCTAGON_ALIVE: usize = 4;
/// The most grudges from earlier Games she's told about, so the brief stays short.
const MOST_GRUDGES: usize = 8;
/// How many of the arena's places stay open until the last two sides are left, however
/// small it gets.
const ALWAYS_OPEN: usize = 2;
/// The fewest tributes for a team Games: three teams of two, so there's a game before the
/// final showdown.
pub const FEWEST_FOR_TEAMS: usize = 6;

/// What a server can tune about its Games (`[features.games.hunger_games]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    /// The most events drawn up close each round, when pictures are on: she picks the
    /// most interesting (Cherry's call), or all of them when there are this many or fewer.
    /// 0 for none.
    pub close_ups: usize,
    /// The most who fight in one Octagon, so its round stays readable (at least 2).
    pub most_in_octagon: usize,
    /// The most rounds the last two sides wander before they meet, whatever is still open.
    pub wander_rounds: usize,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            close_ups: 3,
            most_in_octagon: 4,
            wander_rounds: 2,
        }
    }
}

/// The whole game: the tributes and the rounds played so far.
#[derive(Debug, Clone)]
pub struct Game {
    pub tributes: Vec<Tribute>,
    pub rounds: Vec<Round>,
    /// The prize for the coming Octagon, once the crowd has voted. A legendary weapon
    /// when there was no vote.
    pub prize: Option<Reward>,
    /// How many places the arena has (see [`Game::closed`]). 0 means it never shrinks.
    pub places: usize,
    /// Who killed whom in earlier Games, among these tributes, most often first.
    pub grudges: Vec<Grudge>,
    /// The theme she picked in the Scatter, once it's played.
    pub theme: Option<Theme>,
    pub rules: Rules,
}

impl Game {
    /// A game with these tributes, as (user ID, name).
    pub fn new(tributes: Vec<(u64, String)>) -> Self {
        Game {
            tributes: tributes
                .into_iter()
                .map(|(id, name)| Tribute {
                    id,
                    name,
                    kills: 0,
                    died_in: None,
                    weapon: None,
                    team: None,
                    nerve: fastrand::u32(..100),
                    partner: None,
                })
                .collect(),
            rounds: Vec::new(),
            prize: None,
            theme: None,
            places: 0,
            grudges: Vec::new(),
            rules: Rules::default(),
        }
    }

    /// Takes in who killed whom in earlier Games. Only pairs where both are in this game
    /// count, the most often first.
    pub fn remember(&mut self, past: &[PastKills]) {
        let index = |id: u64| self.tributes.iter().position(|t| t.id == id);
        let mut grudges: Vec<Grudge> = past
            .iter()
            .filter_map(|(killer, victim, times, last)| {
                Some(Grudge {
                    killer: index(*killer)?,
                    victim: index(*victim)?,
                    times: *times,
                    last: last.clone(),
                })
            })
            .filter(|g| g.killer != g.victim && g.times > 0)
            .collect();
        grudges.sort_by_key(|g| (std::cmp::Reverse(g.times), g.killer, g.victim));
        grudges.truncate(MOST_GRUDGES);
        self.grudges = grudges;
    }

    /// The grudges that can still play out: both of them are alive.
    pub fn open_grudges(&self) -> Vec<&Grudge> {
        self.grudges
            .iter()
            .filter(|g| self.tributes[g.killer].alive() && self.tributes[g.victim].alive())
            .collect()
    }

    /// The grudge `killer` settles by killing `victim`, if it's revenge: `victim` killed them
    /// in earlier Games.
    pub fn revenge(&self, killer: usize, victim: usize) -> Option<&Grudge> {
        self.grudges
            .iter()
            .find(|g| g.killer == victim && g.victim == killer)
    }

    /// How many are still alive.
    pub fn alive(&self) -> usize {
        self.tributes.iter().filter(|t| t.alive()).count()
    }

    /// Splits the tributes into random pairs for a team Games, with one on their own when
    /// there's an odd number. Does nothing with fewer than [`FEWEST_FOR_TEAMS`]; then it's an
    /// ordinary Games.
    pub fn pair_up(&mut self) {
        if self.tributes.len() < FEWEST_FOR_TEAMS {
            return;
        }
        let mut order: Vec<usize> = (0..self.tributes.len()).collect();
        fastrand::shuffle(&mut order);
        for pair in order.chunks(2) {
            if let [a, b] = *pair {
                self.tributes[a].partner = Some(b);
                self.tributes[b].partner = Some(a);
            }
        }
    }

    /// Whether this is a team Games.
    pub fn teams(&self) -> bool {
        self.tributes.iter().any(|t| t.partner.is_some())
    }

    /// The team of the tribute at `index`, as the lower index of the pair (or their own
    /// index when they're alone). Teammates share it.
    pub fn team_of(&self, index: usize) -> usize {
        self.tributes[index].partner.map_or(index, |p| p.min(index))
    }

    /// The teams with someone still alive, each with how many of them are, by team.
    fn teams_alive(&self) -> Vec<(usize, usize)> {
        let mut teams: Vec<(usize, usize)> = Vec::new();
        for i in (0..self.tributes.len()).filter(|&i| self.tributes[i].alive()) {
            let team = self.team_of(i);
            match teams.iter_mut().find(|(t, _)| *t == team) {
                Some((_, count)) => *count += 1,
                None => teams.push((team, 1)),
            }
        }
        teams
    }

    /// How many teams have someone alive: in a solo Games, how many are alive.
    pub fn sides(&self) -> usize {
        self.teams_alive().len()
    }

    /// The winners (indexes), once only one team has anyone alive: the last one standing,
    /// or in a team Games both of the last team, a teammate who fell on the way included
    /// (Cherry: pairs win together). Empty while the Games go on.
    pub fn winners(&self) -> Vec<usize> {
        let teams = self.teams_alive();
        let [(team, _)] = teams[..] else {
            return Vec::new();
        };
        (0..self.tributes.len())
            .filter(|&i| self.team_of(i) == team)
            .collect()
    }

    /// Everyone `killer` killed (indexes), in the order they died.
    pub fn victims(&self, killer: usize) -> Vec<usize> {
        self.rounds
            .iter()
            .flat_map(|r| &r.events)
            .flat_map(|e| &e.deaths)
            .filter(|d| d.by == Some(killer))
            .map(|d| d.victim)
            .collect()
    }

    /// How many Octagons the tribute at `index` won.
    pub fn octagon_wins(&self, index: usize) -> u32 {
        self.rounds
            .iter()
            .filter(|r| r.champion == Some(index))
            .count() as u32
    }

    /// Whether the tribute at `index` wears golden armour from an Octagon they won, in the
    /// round at `at` (an index into the rounds).
    pub fn armoured(&self, index: usize, at: usize) -> bool {
        self.rounds.iter().enumerate().any(|(won_in, r)| {
            r.champion == Some(index)
                && r.reward == Some(Reward::Armour)
                && (won_in + 1..=won_in + ARMOUR_ROUNDS).contains(&at)
        })
    }

    /// Who must kill someone in the round at `at`: the champion of the Octagon just before
    /// it, when they won the hunt.
    pub fn hunter(&self, at: usize) -> Option<usize> {
        let before = self.rounds.get(at.checked_sub(1)?)?;
        let hunter = before
            .champion
            .filter(|_| before.reward == Some(Reward::Hunt))?;
        self.tributes[hunter].alive().then_some(hunter)
    }

    /// The weapons won as Octagon prizes: what each champion found in the round they won.
    /// A prize stays one when it's looted, so it can change hands.
    pub fn prizes(&self) -> Vec<&str> {
        self.rounds
            .iter()
            .filter(|r| r.reward == Some(Reward::Weapon))
            .filter_map(|r| {
                let champion = r.champion?;
                r.events
                    .iter()
                    .flat_map(|e| &e.finds)
                    .filter(|(who, _)| *who == champion)
                    .map(|(_, weapon)| weapon.as_str())
                    .next_back()
            })
            .collect()
    }

    /// Whether the tribute at `index` carries an Octagon prize.
    pub fn holds_prize(&self, index: usize) -> bool {
        self.tributes[index]
            .weapon
            .as_deref()
            .is_some_and(|weapon| self.prizes().contains(&weapon))
    }

    /// The cowards, by index: everyone who was alive when an Octagon opened but never
    /// stepped into one. Empty when no Octagon was held.
    pub fn cowards(&self) -> Vec<usize> {
        let octagons: Vec<(usize, &Round)> = self
            .rounds
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r.kind, Kind::Octagon(_)))
            .collect();
        (0..self.tributes.len())
            .filter(|&i| {
                // Dying in a round means being alive when it began.
                let there = |at: usize| self.tributes[i].died_in.is_none_or(|died| died >= at);
                octagons.iter().any(|&(at, _)| there(at))
                    && !octagons.iter().any(|(_, r)| r.entrants.contains(&i))
            })
            .collect()
    }

    /// Each tribute's weapon, in the game's order.
    pub fn weapons(&self) -> Vec<Option<String>> {
        self.tributes.iter().map(|t| t.weapon.clone()).collect()
    }

    /// Each tribute's weapon as drawn on the map of the last round played: what they carry
    /// by the end of it, except that someone who died in it is drawn empty-handed when their
    /// weapon was likely looted: someone else in the same event found a weapon, or one of
    /// the living carries one by the same name. Otherwise the weapon would be drawn twice,
    /// in the looter's hands and by the body (Cherry saw it).
    pub fn weapons_drawn(&self) -> Vec<Option<String>> {
        let mut weapons = self.weapons();
        let Some(round) = self.rounds.last() else {
            return weapons;
        };
        for event in &round.events {
            for death in &event.deaths {
                let victim = death.victim;
                let found_by_another = event.finds.iter().any(|(who, _)| *who != victim);
                let carried = self.tributes[victim]
                    .weapon
                    .as_deref()
                    .is_some_and(|weapon| {
                        self.tributes
                            .iter()
                            .any(|t| t.alive() && t.weapon.as_deref() == Some(weapon))
                    });
                if found_by_another || carried {
                    weapons[victim] = None;
                }
            }
        }
        weapons
    }

    /// The living allies of tribute `index`.
    pub fn allies_of(&self, index: usize) -> Vec<usize> {
        let Some(team) = self.tributes[index].team else {
            return Vec::new();
        };
        (0..self.tributes.len())
            .filter(|&i| {
                i != index && self.tributes[i].alive() && self.tributes[i].team == Some(team)
            })
            .collect()
    }

    /// The places (indexes into the arena's places) closed off in the round at `at` (an
    /// index into the rounds, or the next round's). The arena shrinks once a third of the
    /// tributes have fallen: from then on, places close as more fall, the last ones first,
    /// until only two are left open for the last two sides. Then one more closes with each
    /// round they wander, down to the last one, where they meet (see [`Game::endgame`]).
    /// Places only close when a day or night begins, so an Octagon keeps the arena as it
    /// was.
    pub fn closed(&self, at: usize) -> Range<usize> {
        let count = (0..=at)
            .rev()
            .find(|&j| matches!(self.kind_at(j), Some(Kind::Day(_) | Kind::Night(_))))
            .map_or(0, |j| {
                let wandered = self.endgame_from(j).map_or(0, |from| j - from);
                self.closed_after(self.fallen_before(j)) + wandered
            });
        self.places - count.min(self.places.saturating_sub(1))..self.places
    }

    /// Where the last two sides are in the round at `at`, or `None` before that (or in a
    /// Scatter or an Octagon). They wander while more than one place is open, one more
    /// burning each round, and may meet then too; they must meet once one is left or
    /// they've wandered [`Rules::wander_rounds`] rounds.
    pub fn endgame(&self, at: usize) -> Option<Endgame> {
        let from = self.endgame_from(at)?;
        let open = self.places - self.closed(at).len();
        if open <= 1 || at - from >= self.rules.wander_rounds {
            Some(Endgame::Showdown)
        } else {
            Some(Endgame::Wander)
        }
    }

    /// The first day or night with only two sides left, up to the round at `at`.
    fn endgame_from(&self, at: usize) -> Option<usize> {
        if !matches!(self.kind_at(at), Some(Kind::Day(_) | Kind::Night(_))) {
            return None;
        }
        (0..=at).find(|&j| {
            matches!(self.kind_at(j), Some(Kind::Day(_) | Kind::Night(_))) && self.sides_at(j) == 2
        })
    }

    /// How many sides had someone alive as the round at `at` began.
    fn sides_at(&self, at: usize) -> usize {
        let mut teams = Vec::new();
        for (i, t) in self.tributes.iter().enumerate() {
            if t.died_in.is_none_or(|died| died >= at) && !teams.contains(&self.team_of(i)) {
                teams.push(self.team_of(i));
            }
        }
        teams.len()
    }

    /// Whether Vivy says a Gamemaker line before the round at `at`: as its kind says, and
    /// for the showdown.
    pub fn announced(&self, kind: Kind, at: usize) -> bool {
        kind.announced() || self.endgame(at) == Some(Endgame::Showdown)
    }

    /// The places that close as the round at `at` begins: closed now, but not in the round
    /// before.
    pub fn closing(&self, at: usize) -> Range<usize> {
        let now = self.closed(at);
        let before = match at.checked_sub(1) {
            Some(last) => self.closed(last),
            None => self.places..self.places,
        };
        now.start..before.start
    }

    /// How many places are closed once `fallen` tributes have fallen. The first close as
    /// soon as a third have fallen, then an even share more with each death, so that only
    /// [`ALWAYS_OPEN`] places are left with 2 alive, or 4 in a team Games, which ends
    /// sooner. (Starting at half was too late: in a 10-player team Games it began on
    /// day 4 and only closed 2 of 10 places, Cherry saw it.)
    fn closed_after(&self, fallen: usize) -> usize {
        let total = self.tributes.len();
        let start = total.div_ceil(3);
        let end = total.saturating_sub(if self.teams() { 4 } else { 2 });
        let closable = self.places.saturating_sub(ALWAYS_OPEN);
        if fallen < start {
            return 0;
        }
        // The deaths from `start` to `end`, each closing a share, rounded up so the first
        // one always closes something.
        let steps = end.saturating_sub(start) + 1;
        ((fallen - start + 1) * closable)
            .div_ceil(steps)
            .min(closable)
    }

    /// How many fell before the round at `at`.
    fn fallen_before(&self, at: usize) -> usize {
        self.tributes
            .iter()
            .filter(|t| t.died_in.is_some_and(|died| died < at))
            .count()
    }

    /// The kind of the round at `at`: one played, or the next one.
    fn kind_at(&self, at: usize) -> Option<Kind> {
        match self.rounds.get(at) {
            Some(round) => Some(round.kind),
            None if at == self.rounds.len() => self.next_kind(),
            None => None,
        }
    }

    /// The round to play next, or `None` when the game is over: once one side is left.
    /// Counted in teams, which in a solo Games are the tributes themselves.
    pub fn next_kind(&self) -> Option<Kind> {
        if self.sides() <= 1 {
            return None;
        }
        Some(match self.rounds.last().map(|r| r.kind) {
            None => Kind::Scatter,
            Some(Kind::Scatter) => Kind::Day(1),
            Some(Kind::Day(day)) if self.octagon_due() => Kind::Octagon(day),
            Some(Kind::Day(day) | Kind::Octagon(day)) => Kind::Night(day),
            Some(Kind::Night(day)) => Kind::Day(day + 1),
        })
    }

    /// Whether the Octagon opens after this day. It's rare, so each one is a big moment
    /// (Cherry's call): 12 or more tributes get two, once about a third and again about two
    /// thirds have fallen; 6 to 11 get one, at about a third (half came too late: in a game
    /// of 8 that's day 4, with only 4 left, Cherry saw it); fewer get none. Counted by
    /// deaths, so it follows the game's pace, and only with at least [`OCTAGON_ALIVE`]
    /// alive in at least three sides (the last two wander instead).
    pub fn octagon_due(&self) -> bool {
        let total = self.tributes.len();
        let marks = match total {
            12.. => vec![total.div_ceil(3), (total * 2).div_ceil(3)],
            6..=11 => vec![total.div_ceil(3)],
            _ => Vec::new(),
        };
        let held = self
            .rounds
            .iter()
            .filter(|r| matches!(r.kind, Kind::Octagon(_)))
            .count();
        let fallen = total - self.alive();
        marks.get(held).is_some_and(|&mark| {
            fallen >= mark && self.alive() >= OCTAGON_ALIVE && self.sides() >= 3
        })
    }

    /// Who steps into the Octagon, by index: the living whose nerve (with 15 for each kill)
    /// is at least 60, boldest first, but never fewer than the two boldest or more than four.
    /// Worked out from the game, so the brief and the check agree.
    pub fn entrants(&self) -> Vec<usize> {
        let mut living: Vec<(u32, usize)> = (0..self.tributes.len())
            .filter(|&i| self.tributes[i].alive())
            .map(|i| {
                let t = &self.tributes[i];
                (t.nerve + KILL_NERVE * t.kills, i)
            })
            .collect();
        living.sort_by_key(|&(nerve, i)| (std::cmp::Reverse(nerve), i));
        // Teammates never fight each other, so only the bolder of a pair steps in.
        let mut teams = Vec::new();
        living.retain(|&(_, i)| {
            let team = self.team_of(i);
            let first = !teams.contains(&team);
            teams.push(team);
            first
        });
        let brave = living.iter().filter(|(nerve, _)| *nerve >= BRAVE).count();
        let count = brave
            .clamp(2, self.rules.most_in_octagon.max(2))
            .min(living.len());
        let mut entrants: Vec<usize> = living[..count].iter().map(|&(_, i)| i).collect();
        entrants.sort_unstable();
        entrants
    }

    /// How many should die in the next round, of `kind`, at least and at most. At most 2 in
    /// the Scatter, since everyone runs, one fewer than the fighters in the Octagon (losers
    /// may yield instead), and an eighth
    /// to a sixth on days and nights, so 24 tributes take around 15 rounds and 5 take
    /// around 6. A day or night may pass with nobody dying, but never two in a row. Until
    /// the last two sides at least two stay alive. Then up to a whole side may fall while
    /// they wander (nobody has to), and a whole side falls in the showdown (see
    /// [`Game::endgame`]).
    pub fn deaths_range(&self, kind: Kind) -> (usize, usize) {
        let alive = self.alive();
        if matches!(kind, Kind::Day(_) | Kind::Night(_)) {
            // Everyone left on one of the two sides, so one or two in a team Games.
            let left = self.teams_alive().into_iter().map(|(_, n)| n);
            let (smaller, larger) = (left.clone().min().unwrap_or(1), left.max().unwrap_or(1));
            match self.endgame(self.rounds.len()) {
                Some(Endgame::Wander) => return (0, larger),
                Some(Endgame::Showdown) => return (smaller, larger),
                None => {}
            }
        }
        if kind == Kind::Scatter {
            return (0, alive.saturating_sub(2).min(2));
        }
        if alive <= 2 {
            return (1, 1);
        }
        if let Kind::Octagon(_) = kind {
            let bouts = self.entrants().len().saturating_sub(1);
            return (1, bouts.clamp(1, alive - 2));
        }
        // A hunt from the Octagon means at least one dies.
        let hunted = self.hunter(self.rounds.len()).is_some();
        let share = match kind {
            Kind::Day(_) => 0.12,
            Kind::Night(_) => 0.15,
            Kind::Scatter | Kind::Octagon(_) => unreachable!(),
        };
        let most = alive - 2;
        let max = ((alive as f64 * share).ceil() as usize).clamp(1, most);
        let last_was_quiet = self
            .rounds
            .last()
            .is_none_or(|r| r.events.iter().all(|e| e.deaths.is_empty()));
        let may_be_quiet = matches!(kind, Kind::Day(_) | Kind::Night(_)) && !last_was_quiet;
        let floor = max / 2;
        let min = if floor == 0 && may_be_quiet && !hunted {
            0
        } else {
            floor.max(1)
        };
        (min, max)
    }

    /// The tag of a tribute in what Vivy writes: `T1` for the first.
    pub fn tag(index: usize) -> String {
        format!("T{}", index + 1)
    }

    /// The tribute a tag points at, if it's one of them.
    fn index_of(&self, tag: &str) -> Option<usize> {
        let number: usize = tag
            .trim()
            .trim_matches(['{', '}'])
            .strip_prefix('T')?
            .parse()
            .ok()?;
        (1..=self.tributes.len())
            .contains(&number)
            .then(|| number - 1)
    }

    /// Adds a living tribute to an event's `tributes` when she forgot to list them: they
    /// are tagged in its text or named in its deaths, finds or alliances, and listed in no
    /// event. She sometimes wrote a kill with the victim only in the text and `deaths`,
    /// which cost a retry (Cherry saw one with Noon as T3).
    fn fill_in_tributes(&self, events: &mut [WrittenEvent]) {
        let mut listed: Vec<usize> = events
            .iter()
            .flat_map(|event| &event.tributes)
            .filter_map(|tag| self.index_of(tag))
            .collect();
        for event in events.iter_mut() {
            let named = event
                .deaths
                .iter()
                .flat_map(|death| std::iter::once(&death.tribute).chain(death.by.as_ref()))
                .chain(event.finds.iter().map(|find| &find.tribute))
                .chain(&event.allies)
                .chain(&event.leaves)
                .filter_map(|tag| self.index_of(tag));
            let mut missing: Vec<usize> = tags_in(&event.text).into_iter().chain(named).collect();
            missing.retain(|&i| {
                !listed.contains(&i) && self.tributes.get(i).is_some_and(Tribute::alive)
            });
            for index in missing {
                if !listed.contains(&index) {
                    listed.push(index);
                    event.tributes.push(Game::tag(index));
                }
            }
        }
    }

    /// Checks a round Vivy wrote for `kind`. `Err` says what's wrong in a sentence she can
    /// fix it from.
    pub fn check(&self, kind: Kind, mut written: Written) -> Result<Round, String> {
        if written.events.is_empty() {
            return Err("There are no events.".to_string());
        }
        self.fill_in_tributes(&mut written.events);
        let mut seen = vec![false; self.tributes.len()];
        let mut events = Vec::new();
        let mut dead = 0;
        for event in written.events {
            let text = event.text.trim().to_string();
            if text.is_empty() {
                return Err("An event has no text.".to_string());
            }
            if text.chars().count() > MAX_EVENT {
                return Err(format!(
                    "An event is longer than {MAX_EVENT} characters: keep each to a sentence or two."
                ));
            }
            if event.tributes.is_empty() || event.tributes.len() > MAX_IN_EVENT {
                return Err(format!(
                    "Each event has 1 to {MAX_IN_EVENT} tributes; one has {}.",
                    event.tributes.len()
                ));
            }
            let mut members = Vec::new();
            for tag in &event.tributes {
                let Some(index) = self.index_of(tag) else {
                    return Err(format!("{tag} isn't one of the tributes."));
                };
                if !self.tributes[index].alive() {
                    return Err(format!("{tag} is already dead."));
                }
                if seen[index] {
                    return Err(format!(
                        "{tag} is in more than one event; each living tribute is in exactly one."
                    ));
                }
                seen[index] = true;
                members.push(index);
            }
            let tagged = tags_in(&text);
            for index in &members {
                if !tagged.contains(index) {
                    return Err(format!(
                        "{} is in an event's tributes but its text has no {{{}}}.",
                        Game::tag(*index),
                        Game::tag(*index)
                    ));
                }
            }
            // The dead can be named anywhere (looted, avenged, mourned), but someone alive
            // only in their own event, so they aren't in two places at once. Retries for this
            // were common (Cherry saw four in one game), mostly over the dead.
            let stray = tagged.iter().find(|&&i| {
                !members.contains(&i) && self.tributes.get(i).is_none_or(Tribute::alive)
            });
            if let Some(&stray) = stray {
                return Err(format!(
                    "An event's text names {{{0}}}, who isn't in its tributes. Tag a living tribute only in their own event's text (only the dead can be named anywhere); write around {0} here or move this into their event.",
                    Game::tag(stray)
                ));
            }
            let mut deaths: Vec<Death> = Vec::new();
            for death in event.deaths {
                let victim = self
                    .index_of(&death.tribute)
                    .filter(|i| members.contains(i))
                    .ok_or_else(|| format!("{} dies in an event they aren't in.", death.tribute))?;
                if deaths.iter().any(|d| d.victim == victim) {
                    return Err(format!("{} dies twice.", death.tribute));
                }
                let by = match death.by.as_deref().map(str::trim) {
                    None | Some("") => None,
                    Some(tag) => Some(
                        self.index_of(tag)
                            .filter(|i| members.contains(i) && *i != victim)
                            .ok_or_else(|| {
                                format!(
                                    "{tag} kills {} but isn't another tribute in that event.",
                                    death.tribute
                                )
                            })?,
                    ),
                };
                if by.is_some_and(|by| self.tributes[by].partner == Some(victim)) {
                    return Err(format!(
                        "{} and {} are teammates, and teammates never kill each other.",
                        death.by.as_deref().unwrap_or_default().trim(),
                        death.tribute
                    ));
                }
                deaths.push(Death { victim, by });
            }
            let dies = |i: usize| deaths.iter().any(|d| d.victim == i);
            let member = |tag: &str, what: &str| {
                self.index_of(tag)
                    .filter(|i| members.contains(i))
                    .ok_or_else(|| format!("{tag} {what} in an event they aren't in."))
            };
            let mut finds: Vec<(usize, String)> = Vec::new();
            for find in event.finds {
                let who = member(&find.tribute, "finds a weapon")?;
                if dies(who) {
                    return Err(format!(
                        "{} finds a weapon but dies in the same event; only the living keep weapons.",
                        find.tribute
                    ));
                }
                let weapon = find.weapon.trim().to_string();
                if weapon.is_empty() || weapon.chars().count() > MAX_WEAPON {
                    return Err(format!(
                        "A weapon's name is 1 to {MAX_WEAPON} characters; {}'s isn't.",
                        find.tribute
                    ));
                }
                // One weapon each: the last find in an event is the one kept.
                finds.retain(|(i, _)| *i != who);
                finds.push((who, weapon));
            }
            let mut allies = Vec::new();
            for tag in &event.allies {
                let who = member(tag, "teams up")?;
                if dies(who) {
                    return Err(format!("{tag} teams up but dies in the same event."));
                }
                if !allies.contains(&who) {
                    allies.push(who);
                }
            }
            if allies.len() == 1 {
                return Err("`allies` needs at least two tributes who team up.".to_string());
            }
            let mut leaves = Vec::new();
            for tag in &event.leaves {
                let who = member(tag, "leaves an alliance")?;
                if allies.contains(&who) {
                    return Err(format!("{tag} can't both team up and leave in one event."));
                }
                if !leaves.contains(&who) {
                    leaves.push(who);
                }
            }
            dead += deaths.len();
            // A close-up that tags nobody would draw strangers, so it's left out rather
            // than written again: the round's map still shows the event. So are any past
            // the first few.
            let drawn = events
                .iter()
                .filter(|e: &&Event| e.picture.is_some())
                .count();
            let picture = event
                .picture
                .map(|p| p.trim().to_string())
                .filter(|p| !tags_in(p).is_empty() && drawn < self.rules.close_ups);
            events.push(Event {
                text,
                deaths,
                finds,
                allies,
                leaves,
                picture,
            });
        }
        if let Some(missing) =
            (0..self.tributes.len()).find(|&i| self.tributes[i].alive() && !seen[i])
        {
            return Err(format!(
                "{} isn't in any event; every living tribute is in exactly one.",
                Game::tag(missing)
            ));
        }
        let (min, max) = self.deaths_range(kind);
        if dead < min || dead > max {
            let wanted = if min == max {
                format!("exactly {min}")
            } else {
                format!("{min} to {max}")
            };
            return Err(format!("{dead} died, but this round {wanted} should die."));
        }
        // The Games end once two sides are left, when they meet: they must in the showdown,
        // and may in the rounds before it.
        let now = self.rounds.len();
        let endgame = match kind {
            Kind::Day(_) | Kind::Night(_) => self.endgame(now),
            _ => None,
        };
        let showdown = endgame == Some(Endgame::Showdown);
        let mut after = self.clone();
        for death in events.iter().flat_map(|e| &e.deaths) {
            after.tributes[death.victim].died_in = Some(now);
        }
        let ends = after.sides() == 1;
        if after.sides() == 0 {
            return Err("Nobody is left standing: one side must survive.".to_string());
        }
        if showdown && !ends {
            return Err(
                "In the showdown, one side is wiped out: everyone left on the losing side dies."
                    .to_string(),
            );
        }
        if endgame.is_none() && ends {
            return Err(
                "That wipes out every team but one before the last two: at least two teams must have someone alive after this round."
                    .to_string(),
            );
        }
        // What earlier Octagon champions won. Neither counts in the showdown.
        for death in events.iter().flat_map(|e| &e.deaths) {
            if !showdown && self.armoured(death.victim, now) {
                return Err(format!(
                    "{} wears the golden armour from the Octagon and can't die this round.",
                    Game::tag(death.victim)
                ));
            }
        }
        if let Some(hunter) = self.hunter(now).filter(|_| self.endgame(now).is_none()) {
            let killed = events
                .iter()
                .flat_map(|e| &e.deaths)
                .any(|d| d.by == Some(hunter));
            if !killed {
                return Err(format!(
                    "{} won the hunt in the Octagon, so this round they track someone down and kill them.",
                    Game::tag(hunter)
                ));
            }
        }
        let reward = self.prize.unwrap_or(Reward::Weapon);
        let (entrants, champion) = match kind {
            Kind::Octagon(_) => {
                let entrants = self.entrants();
                let tag = written.champion.unwrap_or_default();
                let champion = self
                    .index_of(&tag)
                    .filter(|i| entrants.contains(i))
                    .ok_or_else(|| {
                        "`champion` must be the tag of the one who steps into the Octagon and wins it.".to_string()
                    })?;
                for death in events.iter().flat_map(|e| &e.deaths) {
                    if death.victim == champion {
                        return Err(format!("{tag} is the champion but dies this round."));
                    }
                    if !entrants.contains(&death.victim) {
                        return Err(format!(
                            "{} dies, but only those in the Octagon may die this round.",
                            Game::tag(death.victim)
                        ));
                    }
                }
                // The weapon is what makes winning worth it, so there always is one.
                let won = events
                    .iter()
                    .flat_map(|e| &e.finds)
                    .any(|(who, _)| *who == champion);
                if reward == Reward::Weapon && !won {
                    return Err(format!(
                        "{tag} wins the Octagon but gets no prize: put the legendary weapon they win in their `finds`."
                    ));
                }
                (entrants, Some(champion))
            }
            _ => (Vec::new(), None),
        };
        let clean =
            |line: Option<String>| line.map(|l| l.trim().to_string()).filter(|l| !l.is_empty());
        let picture = clean(written.picture);
        if let Some(picture) = &picture {
            self.check_picture(kind, showdown || ends, picture, &entrants)?;
        }
        Ok(Round {
            kind,
            gamemaker: clean(written.gamemaker).filter(|_| self.announced(kind, now)),
            events,
            victory: clean(written.victory).filter(|_| ends),
            picture,
            reward: champion.map(|_| reward),
            theme: written
                .theme
                .filter(|_| kind == Kind::Scatter)
                .and_then(|t| {
                    let cut = |text: String, most: usize| text.trim().chars().take(most).collect();
                    let name: String = cut(t.name, MAX_THEME_NAME);
                    (!name.is_empty()).then(|| Theme {
                        name,
                        twist: cut(t.twist, MAX_THEME_PART),
                        surprise: cut(t.surprise, MAX_THEME_PART),
                    })
                }),
            entrants,
            champion,
        })
    }

    /// Checks a round's `picture`: tributes are drawn from their tags, so a picture with
    /// names instead shows strangers (Cherry saw a final showdown drawn with people who
    /// weren't in the game). A fight in the Octagon or the showdown must tag everyone in
    /// it; any other picture must tag someone.
    fn check_picture(
        &self,
        kind: Kind,
        showdown: bool,
        picture: &str,
        entrants: &[usize],
    ) -> Result<(), String> {
        let tagged = tags_in(picture);
        let fighters: Vec<usize> = match kind {
            _ if showdown => (0..self.tributes.len())
                .filter(|&i| self.tributes[i].alive())
                .collect(),
            Kind::Octagon(_) => entrants.to_vec(),
            _ => Vec::new(),
        };
        if let Some(&missing) = fighters.iter().find(|i| !tagged.contains(i)) {
            return Err(format!(
                "The `picture` doesn't tag {{{0}}}, who fights in it: write every tribute in it as their tag, like {{{0}}}, never by name, so they're drawn as themselves.",
                Game::tag(missing)
            ));
        }
        if tagged.is_empty() {
            return Err(
                "The `picture` tags nobody: write every tribute in it as their tag, like {T1}, never by name, so they're drawn as themselves."
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Plays a checked round: the dead die, killers get their kills, the finders get their
    /// weapons, and alliances form and break. Killing an ally ends the killer's alliance.
    pub fn apply(&mut self, round: Round) {
        let index = self.rounds.len();
        if round.theme.is_some() {
            self.theme = round.theme.clone();
        }
        for event in &round.events {
            for death in &event.deaths {
                self.tributes[death.victim].died_in = Some(index);
                if let Some(by) = death.by {
                    self.tributes[by].kills += 1;
                    let team = self.tributes[by].team;
                    if team.is_some() && team == self.tributes[death.victim].team {
                        self.tributes[by].team = None;
                    }
                }
            }
            for (who, weapon) in &event.finds {
                self.tributes[*who].weapon = Some(weapon.clone());
            }
            for &who in &event.leaves {
                self.tributes[who].team = None;
            }
            if !event.allies.is_empty() {
                // Joining someone who already has allies brings you into their alliance.
                let next = self
                    .tributes
                    .iter()
                    .filter_map(|t| t.team)
                    .max()
                    .unwrap_or(0)
                    + 1;
                let team = event
                    .allies
                    .iter()
                    .find_map(|&i| self.tributes[i].team)
                    .unwrap_or(next);
                for &who in &event.allies {
                    self.tributes[who].team = Some(team);
                }
            }
        }
        self.rounds.push(round);
    }

    /// Every kill so far, in order. The weapon is what the killer carried coming into the
    /// event, or else what they found in it (grabbed in the Scatter and swung at once).
    pub fn kills(&self) -> Vec<Kill> {
        let mut carried: Vec<Option<String>> = vec![None; self.tributes.len()];
        let mut kills = Vec::new();
        for (round, played) in self.rounds.iter().enumerate() {
            for (index, event) in played.events.iter().enumerate() {
                for death in &event.deaths {
                    let Some(killer) = death.by else { continue };
                    let found = event
                        .finds
                        .iter()
                        .find(|(who, _)| *who == killer)
                        .map(|(_, weapon)| weapon.clone());
                    kills.push(Kill {
                        killer,
                        victim: death.victim,
                        round,
                        event: index,
                        weapon: carried[killer].clone().or(found),
                    });
                }
                for (who, weapon) in &event.finds {
                    carried[*who] = Some(weapon.clone());
                }
            }
        }
        kills
    }

    /// Who died in the rounds from `from` on, in the order they died.
    pub fn fallen_since(&self, from: usize) -> Vec<&Tribute> {
        self.rounds
            .iter()
            .skip(from)
            .flat_map(|r| &r.events)
            .flat_map(|e| &e.deaths)
            .map(|d| &self.tributes[d.victim])
            .collect()
    }

    /// Everyone from first place to last, by index: the winners, then whoever died last,
    /// and so on.
    pub fn placings(&self) -> Vec<usize> {
        let winners = self.winners();
        let mut order: Vec<usize> = (0..self.tributes.len()).collect();
        order.sort_by_key(|&i| {
            (
                !winners.contains(&i),
                std::cmp::Reverse(self.tributes[i].died_in.unwrap_or(usize::MAX)),
            )
        });
        order
    }
}

/// The tributes an event's text names with `{T1}`-style tags, by index.
pub fn tags_in(text: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{T") {
        let after = &rest[start + 2..];
        match after
            .find('}')
            .and_then(|end| Some((end, after[..end].parse::<usize>().ok()?)))
        {
            Some((end, number)) if number >= 1 => {
                if !found.contains(&(number - 1)) {
                    found.push(number - 1);
                }
                rest = &after[end + 1..];
            }
            _ => {
                rest = after;
            }
        }
    }
    found
}

/// An event's text with each `{T1}`-style tag replaced by `name(index)`.
pub fn fill(text: &str, name: impl Fn(usize) -> String) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("{T") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after
            .find('}')
            .and_then(|end| Some((end, after[..end].parse::<usize>().ok()?)))
        {
            Some((end, number)) if number >= 1 => {
                out.push_str(&name(number - 1));
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str("{T");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(count: u64) -> Game {
        Game::new((1..=count).map(|id| (id, format!("P{id}"))).collect())
    }

    fn event(text: &str, tributes: &[&str], deaths: &[(&str, Option<&str>)]) -> WrittenEvent {
        WrittenEvent {
            text: text.to_string(),
            tributes: tributes.iter().map(|t| t.to_string()).collect(),
            deaths: deaths
                .iter()
                .map(|(tribute, by)| WrittenDeath {
                    tribute: tribute.to_string(),
                    by: by.map(str::to_string),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn written(events: Vec<WrittenEvent>) -> Written {
        Written {
            gamemaker: Some("Welcome!".into()),
            events,
            victory: None,
            picture: None,
            champion: None,
            theme: None,
        }
    }

    #[test]
    fn rounds_go_scatter_day_night() {
        let mut g = game(8);
        assert_eq!(g.next_kind(), Some(Kind::Scatter));
        g.apply(round_with(Kind::Scatter, 0));
        assert_eq!(g.next_kind(), Some(Kind::Day(1)));
        g.apply(round_with(Kind::Day(1), 0));
        assert_eq!(g.next_kind(), Some(Kind::Night(1)));
        g.apply(round_with(Kind::Night(1), 0));
        assert_eq!(g.next_kind(), Some(Kind::Day(2)));
    }

    /// `game(total)` with the first `dead` tributes fallen and `held` Octagons played.
    fn with_fallen(total: u64, dead: usize, held: usize) -> Game {
        let mut g = game(total);
        for t in &mut g.tributes[..dead] {
            t.died_in = Some(0);
        }
        for _ in 0..held {
            g.rounds.push(round_with(Kind::Octagon(1), 0));
        }
        g
    }

    #[test]
    fn the_octagon_opens_by_deaths() {
        // 24 tributes: at 8 fallen, then at 16.
        assert!(!with_fallen(24, 7, 0).octagon_due());
        assert!(with_fallen(24, 8, 0).octagon_due());
        assert!(!with_fallen(24, 15, 1).octagon_due());
        assert!(with_fallen(24, 16, 1).octagon_due());
        assert!(!with_fallen(24, 20, 2).octagon_due());
        // 12 tributes: at 4 and 8, while 4 are alive.
        assert!(with_fallen(12, 4, 0).octagon_due());
        assert!(with_fallen(12, 8, 1).octagon_due());
        assert!(!with_fallen(12, 9, 1).octagon_due());
        // 8 tributes: once, at 3 fallen.
        assert!(!with_fallen(8, 2, 0).octagon_due());
        assert!(with_fallen(8, 3, 0).octagon_due());
        assert!(!with_fallen(8, 3, 1).octagon_due());
        // 5 tributes: never.
        assert!(!with_fallen(5, 1, 0).octagon_due());
        // It comes after a day, then the night follows.
        let mut g = with_fallen(8, 4, 0);
        g.rounds.push(round_with(Kind::Day(2), 0));
        assert_eq!(g.next_kind(), Some(Kind::Octagon(2)));
        g.rounds.push(round_with(Kind::Octagon(2), 0));
        assert_eq!(g.next_kind(), Some(Kind::Night(2)));
    }

    #[test]
    fn the_boldest_step_in() {
        let mut g = game(6);
        for (t, nerve) in g.tributes.iter_mut().zip([10, 70, 20, 65, 30, 5]) {
            t.nerve = nerve;
        }
        assert_eq!(g.entrants(), vec![1, 3]);
        // Nobody brave: still the two boldest.
        g.tributes[1].nerve = 50;
        g.tributes[3].nerve = 40;
        assert_eq!(g.entrants(), vec![1, 3]);
        // Kills add nerve: two kills make P3 (20 + 30) bolder than P2 (50).
        g.tributes[2].kills = 2;
        assert_eq!(g.entrants(), vec![1, 2]);
        // Everyone brave: at most four.
        for t in &mut g.tributes {
            t.nerve = 90;
        }
        assert_eq!(g.entrants(), vec![0, 1, 2, 3]);
        assert_eq!(g.deaths_range(Kind::Octagon(2)), (1, 3));
        // The dead don't step in.
        g.tributes[0].died_in = Some(0);
        assert_eq!(g.entrants(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn the_octagon_needs_a_champion_from_inside() {
        let mut g = game(5);
        for (t, nerve) in g.tributes.iter_mut().zip([90, 80, 10, 10, 10]) {
            t.nerve = nerve;
        }
        let round = |champion: Option<&str>, victim: &str| {
            let mut w = written(vec![
                event(
                    "{T1} and {T2} fight in the cage, and one falls.",
                    &["T1", "T2"],
                    &[(victim, None)],
                ),
                event("{T3}, {T4} and {T5} watch.", &["T3", "T4", "T5"], &[]),
            ]);
            w.champion = champion.map(str::to_string);
            w
        };
        let kind = Kind::Octagon(2);
        assert!(
            g.check(kind, round(None, "T2"))
                .unwrap_err()
                .contains("`champion`")
        );
        assert!(
            g.check(kind, round(Some("T3"), "T2"))
                .unwrap_err()
                .contains("`champion`")
        );
        assert!(
            g.check(kind, round(Some("T1"), "T1"))
                .unwrap_err()
                .contains("dies this round")
        );
        // The champion always wins a prize.
        assert!(
            g.check(kind, round(Some("T1"), "T2"))
                .unwrap_err()
                .contains("no prize")
        );
        let prized = |champion: Option<&str>, victim: &str| {
            let mut w = round(champion, victim);
            w.events[0].finds = vec![WrittenFind {
                tribute: "T1".into(),
                weapon: "the golden halberd".into(),
            }];
            w
        };
        let played = g.check(kind, prized(Some("T1"), "T2")).unwrap();
        assert_eq!(played.entrants, vec![0, 1]);
        assert_eq!(played.champion, Some(0));
        // The prize is kept, and marks whoever carries it.
        let mut after = g.clone();
        after.apply(played);
        assert_eq!(after.prizes(), vec!["the golden halberd"]);
        assert!(after.holds_prize(0));
        assert!(!after.holds_prize(2));
        // Outside the Octagon, nobody dies.
        let mut w = written(vec![
            event("{T1} and {T2} spar, and {T2} yields.", &["T1", "T2"], &[]),
            event(
                "{T3} trips over {T4} and {T5}.",
                &["T3", "T4", "T5"],
                &[("T3", None)],
            ),
        ]);
        w.champion = Some("T1".into());
        assert!(
            g.check(kind, w)
                .unwrap_err()
                .contains("only those in the Octagon")
        );
        // Other rounds have no champion.
        let mut w = round(Some("T1"), "T2");
        w.gamemaker = None;
        let day = g.check(Kind::Day(2), w).unwrap();
        assert_eq!(day.champion, None);
        assert!(day.entrants.is_empty());
    }

    /// A game of 6 where P1 just won an Octagon (round 0) with `reward`.
    fn after_octagon(reward: Reward) -> Game {
        let mut g = game(6);
        g.rounds.push(Round {
            entrants: vec![0, 1],
            champion: Some(0),
            reward: Some(reward),
            ..round_with(Kind::Octagon(1), 0)
        });
        g
    }

    /// Everyone alive in their own event, with `victim` killed by `by`.
    fn night(g: &Game, victim: &str, by: Option<&str>) -> Written {
        let mut w = written(
            (1..=g.tributes.len())
                .filter(|&n| g.tributes[n - 1].alive())
                .filter(|&n| format!("T{n}") != victim && Some(format!("T{n}").as_str()) != by)
                .map(|n| {
                    let tag = format!("T{n}");
                    event(&format!("{{{tag}}} sleeps."), &[tag.as_str()], &[])
                })
                .collect(),
        );
        let mut tags = vec![victim];
        tags.extend(by);
        let text = match by {
            Some(by) => format!("{{{by}}} gets {{{victim}}}."),
            None => format!("{{{victim}}} falls off a cliff."),
        };
        w.events.push(event(&text, &tags, &[(victim, by)]));
        w.gamemaker = None;
        w
    }

    #[test]
    fn golden_armour_keeps_the_champion_alive_for_two_rounds() {
        let mut g = after_octagon(Reward::Armour);
        assert!(g.armoured(0, 1) && g.armoured(0, 2) && !g.armoured(0, 3));
        assert!(!g.armoured(1, 1));
        let err = g
            .check(Kind::Night(1), night(&g, "T1", Some("T2")))
            .unwrap_err();
        assert!(err.contains("golden armour"), "{err}");
        assert!(g.check(Kind::Night(1), night(&g, "T3", Some("T2"))).is_ok());
        // It doesn't decide the showdown.
        for t in &mut g.tributes[2..] {
            t.died_in = Some(0);
        }
        assert_eq!(g.endgame(1), Some(Endgame::Showdown));
        assert!(g.check(Kind::Night(1), night(&g, "T1", Some("T2"))).is_ok());
    }

    #[test]
    fn the_hunt_makes_the_champion_kill_next_round() {
        let g = after_octagon(Reward::Hunt);
        assert_eq!(g.hunter(1), Some(0));
        assert_eq!(g.hunter(2), None);
        // Someone has to die, even when the night could have been quiet.
        assert!(g.deaths_range(Kind::Night(1)).0 >= 1);
        let err = g
            .check(Kind::Night(1), night(&g, "T3", Some("T2")))
            .unwrap_err();
        assert!(err.contains("won the hunt"), "{err}");
        assert!(g.check(Kind::Night(1), night(&g, "T3", Some("T1"))).is_ok());
    }

    #[test]
    fn only_a_weapon_prize_needs_a_find() {
        let mut g = game(5);
        for (t, nerve) in g.tributes.iter_mut().zip([90, 80, 10, 10, 10]) {
            t.nerve = nerve;
        }
        let mut w = written(vec![
            event("{T1} beats {T2}.", &["T1", "T2"], &[("T2", Some("T1"))]),
            event("{T3}, {T4} and {T5} watch.", &["T3", "T4", "T5"], &[]),
        ]);
        w.champion = Some("T1".into());
        assert!(
            g.check(Kind::Octagon(2), w)
                .unwrap_err()
                .contains("no prize")
        );
        g.prize = Some(Reward::Hunt);
        let mut w = written(vec![
            event("{T1} beats {T2}.", &["T1", "T2"], &[("T2", Some("T1"))]),
            event("{T3}, {T4} and {T5} watch.", &["T3", "T4", "T5"], &[]),
        ]);
        w.champion = Some("T1".into());
        let played = g.check(Kind::Octagon(2), w).unwrap();
        assert_eq!(played.reward, Some(Reward::Hunt));
    }

    #[test]
    fn the_last_two_wander_until_the_fire_drives_them_together() {
        let mut g = game(2);
        g.places = 3;
        assert_eq!(g.next_kind(), Some(Kind::Scatter));
        assert_eq!(g.deaths_range(Kind::Scatter), (0, 0));
        assert_eq!(g.endgame(0), None);
        g.rounds.push(round_with(Kind::Scatter, 0));
        // Day 1: all three places are open, so they wander: they may meet, or not.
        assert_eq!(g.endgame(1), Some(Endgame::Wander));
        assert_eq!(g.deaths_range(Kind::Day(1)), (0, 1));
        assert_eq!(g.closed(1), 3..3);
        let mut early = written(vec![event(
            "{T2} tracks {T1} down.",
            &["T1", "T2"],
            &[("T1", Some("T2"))],
        )]);
        early.victory = Some("You found them.".into());
        let met = g.check(Kind::Day(1), early).unwrap();
        assert_eq!(met.victory.as_deref(), Some("You found them."));
        // Only the showdown gets a Gamemaker line.
        assert_eq!(met.gamemaker, None);
        let mut quiet = written(vec![event(
            "{T1} and {T2} just miss each other.",
            &["T1", "T2"],
            &[],
        )]);
        quiet.victory = Some("Too soon.".into());
        assert_eq!(g.check(Kind::Day(1), quiet).unwrap().victory, None);
        g.rounds.push(round_with(Kind::Day(1), 0));
        // Night 1: one more place burns each round they wander.
        assert_eq!(g.closed(2), 2..3);
        assert_eq!(g.closing(2), 2..3);
        assert_eq!(g.endgame(2), Some(Endgame::Wander));
        g.rounds.push(round_with(Kind::Night(1), 0));
        // Day 2: one place is left, so they meet there, and one of them dies.
        assert_eq!(g.closed(3), 1..3);
        assert_eq!(g.endgame(3), Some(Endgame::Showdown));
        assert_eq!(g.deaths_range(Kind::Day(2)), (1, 1));
        assert!(g.announced(Kind::Day(2), 3) && !g.announced(Kind::Day(1), 1));
        let mut w = written(vec![event(
            "{T1} finds {T2} in #room-0.",
            &["T1", "T2"],
            &[("T2", Some("T1"))],
        )]);
        w.victory = Some("Well done.".into());
        let round = g.check(Kind::Day(2), w).unwrap();
        assert_eq!(round.victory.as_deref(), Some("Well done."));
        assert_eq!(round.gamemaker.as_deref(), Some("Welcome!"));
        g.apply(round);
        assert_eq!(g.next_kind(), None);
        assert_eq!(g.winners(), vec![0]);
        // With many places still open, they wander two rounds at most.
        let mut g = game(2);
        g.places = 8;
        for kind in [Kind::Scatter, Kind::Day(1), Kind::Night(1)] {
            g.rounds.push(round_with(kind, 0));
        }
        assert_eq!(g.endgame(3), Some(Endgame::Showdown));
        // Three sides left isn't the endgame yet.
        let mut quiet = game(3);
        quiet.places = 3;
        quiet.rounds.push(round_with(Kind::Scatter, 0));
        assert_eq!(quiet.endgame(1), None);
    }

    /// A round in which `deaths` tributes died, for the pacing tests.
    #[test]
    fn the_arena_shrinks_after_a_third_have_fallen() {
        // 14 tributes in 14 places, after night 1: with `dead` fallen, how many places
        // are closed as day 2 begins.
        let closed = |dead: usize| {
            let mut g = game(14);
            g.places = 14;
            g.apply(round_with(Kind::Night(1), dead));
            g.closed(1)
        };
        assert_eq!(closed(4), 14..14);
        // From 5 fallen, 12 places close over the 8 deaths to the final two, the last
        // places first.
        assert_eq!(closed(5), 12..14);
        assert_eq!(closed(8), 8..14);
        assert_eq!(closed(10), 5..14);
        assert_eq!(closed(11), 3..14);
        // 6 tributes: half of the places close at 4 left.
        let mut six = game(6);
        six.places = 6;
        six.apply(round_with(Kind::Night(1), 2));
        assert_eq!(six.closed(1), 4..6);
        // A team Games of 10 in 8 places starts at 4 fallen and closes faster.
        let closed_teams = |dead: usize| {
            let mut g = teamed(10);
            g.places = 8;
            g.apply(round_with(Kind::Night(1), dead));
            g.closed(1)
        };
        assert_eq!(closed_teams(3), 8..8);
        assert_eq!(closed_teams(4), 6..8);
        assert_eq!(closed_teams(5), 4..8);
        // An arena with no places never shrinks.
        let mut g = game(14);
        g.apply(round_with(Kind::Night(1), 11));
        assert!(g.closed(1).is_empty());
    }

    #[test]
    fn places_close_only_as_days_and_nights_begin() {
        let mut g = game(14);
        g.places = 14;
        g.apply(round_with(Kind::Night(1), 8));
        // Day 2 closes six places.
        assert_eq!(g.closing(1), 8..14);
        g.apply(round_with(Kind::Day(2), 0));
        g.tributes[8].died_in = Some(1);
        // The Octagon that follows keeps the arena as it was, though one more fell.
        assert_eq!(g.next_kind(), Some(Kind::Octagon(2)));
        assert_eq!(g.closed(2), 8..14);
        assert!(g.closing(2).is_empty());
        g.apply(round_with(Kind::Octagon(2), 0));
        // Night 2 closes the next ones.
        assert_eq!(g.next_kind(), Some(Kind::Night(2)));
        assert_eq!(g.closed(3), 6..14);
        assert_eq!(g.closing(3), 6..8);
        // The first rounds close nothing.
        assert!(g.closing(0).is_empty());
    }

    #[test]
    fn grudges_come_from_earlier_games() {
        let mut g = game(4);
        // P1 killed P2 twice and P3 once; someone not here killed P4.
        let spoon = Blow {
            weapon: Some("spoon".into()),
            ..Default::default()
        };
        g.remember(&[
            (1, 3, 1, None),
            (1, 2, 2, Some(spoon.clone())),
            (99, 4, 5, None),
            (2, 2, 1, None),
        ]);
        assert_eq!(
            g.grudges,
            vec![
                Grudge {
                    killer: 0,
                    victim: 1,
                    times: 2,
                    last: Some(spoon),
                },
                Grudge {
                    killer: 0,
                    victim: 2,
                    times: 1,
                    last: None,
                },
            ]
        );
        assert_eq!(g.grudges[0].how_often(), "twice");
        // P2 killing P1 now is revenge; the other way round isn't.
        assert!(g.revenge(1, 0).is_some());
        assert!(g.revenge(0, 1).is_none());
        // Once either is dead, the grudge can't play out anymore.
        g.tributes[2].died_in = Some(0);
        assert_eq!(g.open_grudges().len(), 1);
    }

    #[test]
    fn a_looted_weapon_is_drawn_once() {
        let mut g = game(4);
        g.tributes[0].weapon = Some("ban hammer".into());
        g.tributes[2].weapon = Some("spoon".into());
        let mut round = round_with(Kind::Day(1), 0);
        round.events = vec![
            // P2 kills P1 and takes the hammer.
            Event {
                deaths: vec![Death {
                    victim: 0,
                    by: Some(1),
                }],
                finds: vec![(1, "ban hammer".into())],
                ..Default::default()
            },
            // P4 kills P3 and takes nothing: the spoon lies by the body.
            Event {
                deaths: vec![Death {
                    victim: 2,
                    by: Some(3),
                }],
                ..Default::default()
            },
        ];
        g.apply(round);
        assert_eq!(
            g.weapons_drawn(),
            vec![None, Some("ban hammer".into()), Some("spoon".into()), None]
        );
    }

    /// `game(count)` in pairs: P1 with P2, P3 with P4, and so on.
    fn teamed(count: u64) -> Game {
        let mut g = game(count);
        for i in 0..g.tributes.len() / 2 * 2 {
            g.tributes[i].partner = Some(i ^ 1);
        }
        g
    }

    #[test]
    fn teams_are_random_pairs_of_six_or_more() {
        let mut g = game(7);
        g.pair_up();
        assert!(g.teams());
        let alone: Vec<usize> = (0..7)
            .filter(|&i| g.tributes[i].partner.is_none())
            .collect();
        assert_eq!(alone.len(), 1);
        for (i, t) in g.tributes.iter().enumerate() {
            if let Some(p) = t.partner {
                assert_eq!(g.tributes[p].partner, Some(i));
                assert_eq!(g.team_of(i), g.team_of(p));
            }
        }
        assert_eq!(g.sides(), 4);
        let mut few = game(5);
        few.pair_up();
        assert!(!few.teams());
    }

    #[test]
    fn a_team_games_ends_when_one_team_is_left() {
        let mut g = teamed(6);
        assert_eq!(g.next_kind(), Some(Kind::Scatter));
        // P1 and P3 fall: three teams still have someone.
        g.tributes[0].died_in = Some(0);
        g.tributes[2].died_in = Some(0);
        g.rounds.push(round_with(Kind::Scatter, 0));
        assert_eq!(g.next_kind(), Some(Kind::Day(1)));
        // P2 falls too: two teams are left, and with no places to wander it's the showdown
        // at once, where everyone on one side dies (P4 alone, or P5 and P6).
        g.tributes[1].died_in = Some(0);
        assert_eq!(g.next_kind(), Some(Kind::Day(1)));
        assert_eq!(g.endgame(1), Some(Endgame::Showdown));
        assert_eq!(g.deaths_range(Kind::Day(1)), (1, 2));
        assert!(g.winners().is_empty());
        // P5 and P6 win it together, P6 though they fell.
        g.tributes[3].died_in = Some(1);
        g.tributes[5].died_in = Some(1);
        assert_eq!(g.next_kind(), None);
        assert_eq!(g.winners(), vec![4, 5]);
        assert_eq!(g.placings()[..3], [4, 5, 3]);
        // A solo game's winner is the last one standing.
        let mut solo = game(3);
        solo.tributes[0].died_in = Some(0);
        solo.tributes[2].died_in = Some(1);
        assert_eq!(solo.winners(), vec![1]);
    }

    #[test]
    fn teammates_never_kill_each_other_and_teams_end_in_the_showdown() {
        let g = teamed(6);
        let w = written(vec![
            event("{T1} turns on {T2}.", &["T1", "T2"], &[("T2", Some("T1"))]),
            event(
                "{T3}, {T4}, {T5} and {T6} hide.",
                &["T3", "T4", "T5", "T6"],
                &[],
            ),
        ]);
        assert!(
            g.check(Kind::Day(1), w)
                .unwrap_err()
                .contains("teammates never kill")
        );
        // A day can't wipe out every team but one.
        let mut g = teamed(6);
        for i in [0, 1, 2] {
            g.tributes[i].died_in = Some(0);
        }
        g.rounds.push(round_with(Kind::Night(1), 0));
        // Three left in two teams is the showdown; with a third team it's a day.
        let mut g7 = teamed(7);
        for i in [0, 1, 2] {
            g7.tributes[i].died_in = Some(0);
        }
        g7.rounds.push(round_with(Kind::Night(1), 0));
        assert_eq!(g7.next_kind(), Some(Kind::Day(2)));
        // Two of the three teams falling at once (the Scatter allows two deaths) is too many.
        let wipe = written(vec![
            event("{T4} trips.", &["T4"], &[("T4", None)]),
            event("{T7} trips.", &["T7"], &[("T7", None)]),
            event("{T5} and {T6} watch.", &["T5", "T6"], &[]),
        ]);
        let err = g7.check(Kind::Scatter, wipe).unwrap_err();
        assert!(err.contains("at least two teams"), "{err}");
        // In the showdown, a whole side must fall.
        assert_eq!(g.endgame(1), Some(Endgame::Showdown));
        let half = written(vec![event(
            "{T4} fights {T5} and {T6}.",
            &["T4", "T5", "T6"],
            &[("T5", Some("T4"))],
        )]);
        assert!(
            g.check(Kind::Day(2), half)
                .unwrap_err()
                .contains("one side is wiped out")
        );
        let done = written(vec![event(
            "{T5} and {T6} corner {T4}.",
            &["T4", "T5", "T6"],
            &[("T4", Some("T5"))],
        )]);
        assert!(g.check(Kind::Day(2), done).is_ok());
    }

    #[test]
    fn only_one_of_a_team_steps_into_the_octagon() {
        let mut g = teamed(6);
        for (t, nerve) in g.tributes.iter_mut().zip([90, 80, 70, 10, 10, 5]) {
            t.nerve = nerve;
        }
        // P2 is bold but P1 is bolder, and they're a team.
        assert_eq!(g.entrants(), vec![0, 2]);
    }

    #[test]
    fn pictures_tag_who_is_in_them() {
        let mut g = game(2);
        g.rounds.push(round_with(Kind::Scatter, 0));
        let finale = |picture: &str| {
            let mut w = written(vec![event(
                "{T1} beats {T2}.",
                &["T1", "T2"],
                &[("T2", Some("T1"))],
            )]);
            w.picture = Some(picture.into());
            g.check(Kind::Day(1), w)
        };
        // Names instead of tags draw strangers.
        assert!(
            finale("P1 beats P2 in the cage.")
                .unwrap_err()
                .contains("doesn't tag {T1}")
        );
        assert!(
            finale("{T1} beats P2 in the cage.")
                .unwrap_err()
                .contains("doesn't tag {T2}")
        );
        assert!(finale("{T1} beats {T2} in the cage.").is_ok());
        // Other rounds must tag someone.
        let g = game(3);
        let mut w = written(vec![event(
            "{T1}, {T2} and {T3} nap.",
            &["T1", "T2", "T3"],
            &[],
        )]);
        w.picture = Some("Everyone naps in the woods.".into());
        assert!(
            g.check(Kind::Scatter, w)
                .unwrap_err()
                .contains("tags nobody")
        );
    }

    #[test]
    fn close_ups_without_tags_are_left_out() {
        let g = game(3);
        let mut nap = event("{T1} and {T2} nap.", &["T1", "T2"], &[]);
        nap.picture = Some(" {T1} and {T2} snore under a tree. ".into());
        let mut swim = event("{T3} swims.", &["T3"], &[]);
        swim.picture = Some("P3 swims in a lake.".into());
        let round = g.check(Kind::Scatter, written(vec![nap, swim])).unwrap();
        assert_eq!(
            round.events[0].picture.as_deref(),
            Some("{T1} and {T2} snore under a tree.")
        );
        assert_eq!(round.events[1].picture, None);
        // Only the first few are drawn.
        let events = (1..=5)
            .map(|i| {
                let tag = format!("T{i}");
                let mut nap = event(&format!("{{{tag}}} naps."), &[&tag], &[]);
                nap.picture = Some(format!("{{{tag}}} naps."));
                nap
            })
            .collect();
        let round = game(5).check(Kind::Scatter, written(events)).unwrap();
        let drawn = round.events.iter().filter(|e| e.picture.is_some()).count();
        assert_eq!(drawn, Rules::default().close_ups);
    }

    fn round_with(kind: Kind, deaths: usize) -> Round {
        Round {
            kind,
            gamemaker: None,
            events: (0..deaths)
                .map(|victim| Event {
                    text: String::new(),
                    deaths: vec![Death { victim, by: None }],
                    ..Default::default()
                })
                .collect(),
            victory: None,
            picture: None,
            entrants: Vec::new(),
            champion: None,
            reward: None,
            theme: None,
        }
    }

    #[test]
    fn pacing_keeps_a_final_two() {
        let mut g = game(24);
        // Everyone runs in the Scatter, so few die.
        assert_eq!(g.deaths_range(Kind::Scatter), (0, 2));
        g.rounds.push(round_with(Kind::Scatter, 0));
        // The first day can't be quiet after a quiet Scatter.
        assert_eq!(g.deaths_range(Kind::Day(1)), (1, 3));
        let mut g = game(3);
        assert_eq!(g.deaths_range(Kind::Scatter), (0, 1));
        g.rounds.push(round_with(Kind::Scatter, 1));
        assert_eq!(g.deaths_range(Kind::Day(1)), (0, 1));
        assert_eq!(g.deaths_range(Kind::Octagon(2)), (1, 1));
        let mut two = game(2);
        two.rounds.push(round_with(Kind::Scatter, 0));
        assert_eq!(two.deaths_range(Kind::Day(1)), (1, 1));
        for alive in 3..=24 {
            let mut g = game(alive as u64);
            g.rounds.push(round_with(Kind::Scatter, 1));
            for kind in [
                Kind::Scatter,
                Kind::Day(1),
                Kind::Night(1),
                Kind::Octagon(2),
            ] {
                let (min, max) = g.deaths_range(kind);
                assert!(
                    min <= max && max >= 1 && max <= alive - 2,
                    "{kind:?} {alive}"
                );
            }
        }
    }

    #[test]
    fn weapons_and_alliances_carry_over() {
        let mut g = game(5);
        let mut found = event(
            "{T1} pulls a vinyl razor from a crate while {T2} and {T3} shake hands.",
            &["T1", "T2", "T3"],
            &[],
        );
        found.finds = vec![WrittenFind {
            tribute: "T1".into(),
            weapon: " vinyl razor ".into(),
        }];
        found.allies = vec!["T2".into(), "T3".into()];
        let round = g
            .check(
                Kind::Scatter,
                written(vec![found, event("{T4} and {T5} run.", &["T4", "T5"], &[])]),
            )
            .unwrap();
        g.apply(round);
        assert_eq!(g.tributes[0].weapon.as_deref(), Some("vinyl razor"));
        assert_eq!(g.allies_of(1), vec![2]);
        assert!(g.allies_of(0).is_empty());

        // T4 joins them; then T2 kills their ally T3, which ends T2's alliance.
        let mut joined = event("{T4} joins {T3}.", &["T3", "T4"], &[]);
        joined.allies = vec!["T4".into(), "T3".into()];
        let betrayal = event("{T2} drowns {T5}.", &["T2", "T5"], &[("T5", Some("T2"))]);
        let round = g
            .check(
                Kind::Day(1),
                written(vec![joined, betrayal, event("{T1} naps.", &["T1"], &[])]),
            )
            .unwrap();
        g.apply(round);
        assert_eq!(g.allies_of(2), vec![1, 3]);
        let mut stab = event("{T2} betrays {T3}.", &["T2", "T3"], &[("T3", Some("T2"))]);
        stab.finds = vec![WrittenFind {
            tribute: "T2".into(),
            weapon: "T3's spoon".into(),
        }];
        let rest = event("{T1} and {T4} hide.", &["T1", "T4"], &[]);
        let round = g.check(Kind::Night(1), written(vec![stab, rest])).unwrap();
        g.apply(round);
        assert!(g.allies_of(1).is_empty(), "the betrayer is on their own");
        assert_eq!(g.tributes[1].weapon.as_deref(), Some("T3's spoon"));
        assert_eq!(g.weapons()[0].as_deref(), Some("vinyl razor"));
    }

    #[test]
    fn finds_and_alliances_are_checked() {
        let g = game(3);
        let check = |e: WrittenEvent| {
            let rest = event("{T3} waits.", &["T3"], &[]);
            g.check(Kind::Scatter, written(vec![e, rest])).unwrap_err()
        };
        let mut outside = event("{T1} and {T2} run.", &["T1", "T2"], &[]);
        outside.finds = vec![WrittenFind {
            tribute: "T3".into(),
            weapon: "rock".into(),
        }];
        assert!(check(outside).contains("T3 finds a weapon in an event they aren't in"));
        let mut dying = event("{T1} kills {T2}.", &["T1", "T2"], &[("T2", Some("T1"))]);
        dying.finds = vec![WrittenFind {
            tribute: "T2".into(),
            weapon: "rock".into(),
        }];
        assert!(check(dying).contains("dies in the same event"));
        let mut long = event("{T1} and {T2} run.", &["T1", "T2"], &[]);
        long.finds = vec![WrittenFind {
            tribute: "T1".into(),
            weapon: "a".repeat(61),
        }];
        assert!(check(long).contains("1 to 60 characters"));
        let mut alone = event("{T1} and {T2} run.", &["T1", "T2"], &[]);
        alone.allies = vec!["T1".into()];
        assert!(check(alone).contains("at least two"));
        let mut both = event("{T1} and {T2} run.", &["T1", "T2"], &[]);
        both.allies = vec!["T1".into(), "T2".into()];
        both.leaves = vec!["T2".into()];
        assert!(check(both).contains("both team up and leave"));
    }

    #[test]
    fn the_scatter_picks_a_theme() {
        let mut g = game(2);
        let theme = |name: &str| Theme {
            name: name.into(),
            twist: " Acid rain at noon. ".into(),
            surprise: "The Octagon floods.".into(),
        };
        let mut w = written(vec![event("{T1} and {T2} run.", &["T1", "T2"], &[])]);
        w.theme = Some(theme("  The Static Season "));
        let round = g.check(Kind::Scatter, w).unwrap();
        assert_eq!(round.theme.as_ref().unwrap().name, "The Static Season");
        assert_eq!(round.theme.as_ref().unwrap().twist, "Acid rain at noon.");
        g.apply(round);
        assert_eq!(g.theme.as_ref().unwrap().surprise, "The Octagon floods.");
        // Only the Scatter picks one, and a theme with no name is dropped.
        let mut w = written(vec![event("{T1} and {T2} nap.", &["T1", "T2"], &[])]);
        w.theme = Some(theme("Another"));
        let mut quiet = game(3);
        quiet.rounds.push(round_with(Kind::Scatter, 1));
        let mut w3 = written(vec![event(
            "{T1}, {T2} and {T3} nap.",
            &["T1", "T2", "T3"],
            &[],
        )]);
        w3.theme = Some(theme("Another"));
        assert_eq!(quiet.check(Kind::Day(1), w3).unwrap().theme, None);
        w.theme = Some(theme(" "));
        assert_eq!(game(2).check(Kind::Scatter, w).unwrap().theme, None);
    }

    #[test]
    fn a_good_round_is_applied() {
        let mut g = game(4);
        let round = g
            .check(
                Kind::Scatter,
                written(vec![
                    event(
                        "{T1} pushes {T2} off a cliff.",
                        &["T1", "T2"],
                        &[("T2", Some("T1"))],
                    ),
                    event("{T3} and {T4} share a tent.", &["T3", "T4"], &[]),
                ]),
            )
            .unwrap();
        assert_eq!(round.gamemaker.as_deref(), Some("Welcome!"));
        assert_eq!(round.picture, None);
        g.apply(round);
        assert_eq!(g.alive(), 3);
        assert_eq!(g.tributes[0].kills, 1);
        assert_eq!(g.tributes[1].died_in, Some(0));
        assert_eq!(g.fallen_since(0)[0].name, "P2");
        assert_eq!(g.victims(0), vec![1]);
        assert_eq!(g.victims(2), Vec::<usize>::new());
        assert!(g.winners().is_empty());
    }

    #[test]
    fn everyone_must_be_in_exactly_one_event() {
        let g = game(3);
        let missing = g.check(
            Kind::Night(1),
            written(vec![event(
                "{T1} kills {T2}.",
                &["T1", "T2"],
                &[("T2", Some("T1"))],
            )]),
        );
        assert!(missing.unwrap_err().contains("T3 isn't in any event"));
        let twice = g.check(
            Kind::Night(1),
            written(vec![
                event("{T1} kills {T2}.", &["T1", "T2"], &[("T2", Some("T1"))]),
                event("{T1} and {T3} nap.", &["T1", "T3"], &[]),
            ]),
        );
        assert!(twice.unwrap_err().contains("more than one event"));
    }

    #[test]
    fn deaths_must_fit_the_pacing() {
        let g = game(3);
        let nobody = g.check(
            Kind::Night(1),
            written(vec![event(
                "{T1}, {T2} and {T3} hide.",
                &["T1", "T2", "T3"],
                &[],
            )]),
        );
        assert_eq!(
            nobody.unwrap_err(),
            "0 died, but this round exactly 1 should die."
        );
    }

    #[test]
    fn forgotten_tributes_are_filled_in() {
        let g = game(3);
        // T3 dies in the text and in deaths but isn't listed, and in no other event.
        let round = g
            .check(
                Kind::Day(1),
                written(vec![
                    event("{T1} runs {T3} through.", &["T1"], &[("T3", Some("T1"))]),
                    event("{T2} polishes a trophy.", &["T2"], &[]),
                ]),
            )
            .unwrap();
        assert_eq!(round.events[0].deaths[0].victim, 2);
    }

    #[test]
    fn tags_must_match_the_text_and_the_living() {
        let mut g = game(3);
        let stray = g.check(
            Kind::Night(1),
            written(vec![
                event("{T1} thinks of {T2}.", &["T1"], &[]),
                event("{T2} and {T3} fight.", &["T2", "T3"], &[("T3", Some("T2"))]),
            ]),
        );
        assert!(stray.unwrap_err().contains("isn't in its tributes"));
        g.tributes[2].died_in = Some(0);
        g.rounds.push(round_with(Kind::Scatter, 0));
        let ghost = g.check(
            Kind::Day(1),
            written(vec![event("{T3} haunts.", &["T3"], &[])]),
        );
        assert_eq!(ghost.unwrap_err(), "T3 is already dead.");
        let unknown = g.check(
            Kind::Day(1),
            written(vec![event("{T9} appears.", &["T9"], &[])]),
        );
        assert_eq!(unknown.unwrap_err(), "T9 isn't one of the tributes.");
        // The dead can be named in any event: T3 is dead now.
        let looted = g.check(
            Kind::Day(1),
            written(vec![event(
                "{T1} loots {T3}'s body, then beats {T2}.",
                &["T1", "T2"],
                &[("T2", Some("T1"))],
            )]),
        );
        assert!(looted.is_ok(), "{looted:?}");
        // A stray tag past the tributes is still refused.
        let stray = g.check(
            Kind::Day(1),
            written(vec![event(
                "{T1} beats {T2} for {T9}.",
                &["T1", "T2"],
                &[("T2", Some("T1"))],
            )]),
        );
        assert!(stray.unwrap_err().contains("{T9}"));
    }

    #[test]
    fn a_killer_must_be_someone_else_in_the_event() {
        let mut g = game(2);
        g.rounds.push(round_with(Kind::Scatter, 0));
        let suicide = g.check(
            Kind::Day(1),
            written(vec![event(
                "{T1} and {T2} duel.",
                &["T1", "T2"],
                &[("T2", Some("T2"))],
            )]),
        );
        assert!(suicide.unwrap_err().contains("isn't another tribute"));
        let accident = g.check(
            Kind::Day(1),
            written(vec![event(
                "{T1} and {T2} duel.",
                &["T1", "T2"],
                &[("T2", None)],
            )]),
        );
        assert!(accident.is_ok());
    }

    #[test]
    fn placings_put_the_winner_first_and_the_first_dead_last() {
        let mut g = game(3);
        g.tributes[0].died_in = Some(0);
        g.tributes[2].died_in = Some(1);
        assert_eq!(g.placings(), [1, 2, 0]);
    }

    #[test]
    fn tags_are_filled_with_names() {
        let filled = fill("{T1} hugs {T12}. {T} {Tx} {T0}", |i| format!("<{i}>"));
        assert_eq!(filled, "<0> hugs <11>. {T} {Tx} {T0}");
        assert_eq!(tags_in("{T2} and {T1} and {T2}"), vec![1, 0]);
        // Malformed `{T` prefixes must advance past `{T`, matching `fill`, instead of skipping
        // over a valid tag that follows.
        assert_eq!(tags_in("{Toops {T1} and {T{T3}"), vec![0, 2]);
        assert_eq!(
            fill("{Toops {T1} and {T{T3}", |i| format!("<{i}>")),
            "{Toops <0> and {T<2>"
        );
    }
}
