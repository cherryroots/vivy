//! The wheel's Discord parts besides the picture: the status buttons, the menus, the bet
//! slip and modal, and the button IDs. Everything here takes plain values and builds messages;
//! nothing talks to Discord or the database.

use std::collections::HashMap;

use twilight_model::channel::message::component::{ButtonStyle, Component};

use crate::util::discord::{Modal, TextBox, button, buttons, emoji, menu, menu_option, menu_row};

use super::ledger::{
    BET_CAP, CLAIM, RoundLedger, Rules, STARTING_BALANCE, Season, TAX_THRESHOLD, can_undo,
    check_bet, is_season_over,
};
use crate::util::{count, shorten};

/// Display names by user ID, looked up before rendering.
pub type Names = HashMap<u64, String>;

/// What a select menu is for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PickKind {
    /// Pick an option to bet on; the bet slip follows.
    Place,
    /// Pick one of your bets to remove.
    Remove,
    /// Pick the winner (admins).
    Winner,
}

impl PickKind {
    fn as_str(self) -> &'static str {
        match self {
            PickKind::Place => "place",
            PickKind::Remove => "remove",
            PickKind::Winner => "winner",
        }
    }

    fn parse(text: &str) -> Option<PickKind> {
        match text {
            "place" => Some(PickKind::Place),
            "remove" => Some(PickKind::Remove),
            "winner" => Some(PickKind::Winner),
            _ => None,
        }
    }
}

/// Every button, menu and modal this feature makes. The ID text is built and parsed only
/// here. `round` is a round's database ID; `message` is the status message to update.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Show the server's current round on this status message.
    Current,
    Claim {
        round: i64,
    },
    /// Opens the menu of options to bet on.
    Bet {
        round: i64,
    },
    /// Opens the bet pick menu from an ephemeral message (Claim followup or bet slip's
    /// "Another Option"), remembering the public status message to redraw.
    BetFor {
        round: i64,
        message: u64,
    },
    /// Opens the menu of your bets to remove.
    Unbet {
        round: i64,
    },
    /// Removes your bet on `on` directly from the bet slip.
    RemoveSlip {
        round: i64,
        on: u64,
        message: u64,
    },
    /// Opens the menu to pick the winner (admins).
    Winner {
        round: i64,
    },
    /// Confirms setting `on` as the winner of `round` (admins).
    ConfirmWinner {
        round: i64,
        on: u64,
        message: u64,
    },
    /// Cancels an ephemeral confirmation card.
    CancelConfirm,
    /// Clears the winner of a resolved round (admins).
    Undo {
        round: i64,
    },
    /// Navigates the status message to another round (`index`) of `season`.
    Nav {
        season: i64,
        index: usize,
    },
    /// Shows the season's balance history chart ephemerally.
    Graph {
        season: i64,
    },
    /// A menu from [`Action::Bet`], [`Action::Unbet`] or [`Action::Winner`]. The picked user
    /// is the selected value. A big wheel needs several menus; `part` is which one (0 to 4),
    /// since the menus of one message need different IDs.
    Pick {
        kind: PickKind,
        round: i64,
        message: u64,
        part: u8,
    },
    /// The button under "This message shows an older round": shows the current round on
    /// status message `message`.
    Refresh {
        message: u64,
    },
    /// A bet slip button: bet `percent`% of the round's money on `on`.
    Stake {
        round: i64,
        on: u64,
        message: u64,
        percent: i64,
    },
    /// A bet slip button: bet an exact `amount` (e.g. "Max remaining") on `on`.
    StakeExact {
        round: i64,
        on: u64,
        message: u64,
        amount: i64,
    },
    /// The bet slip's "Other amount" button, which opens the amount modal.
    Other {
        round: i64,
        on: u64,
        message: u64,
    },
    /// The bet amount modal.
    Amount {
        round: i64,
        on: u64,
        message: u64,
    },
    /// The button of `/wheel reset`, which opens the confirm modal. `season` is the
    /// season that was active when the command ran (0 if there was none), so a
    /// confirmation from before another reset can't end the season that reset started.
    Reset {
        keep_options: bool,
        season: i64,
    },
    /// The confirm modal of `/wheel reset`, with the same values as [`Action::Reset`].
    NewSeason {
        keep_options: bool,
        season: i64,
    },
    /// Explains the rules of a season, privately.
    Help {
        season: i64,
    },
    /// Opens the modal to change your name on the wheel. `round` is the round the status
    /// message shows, to redraw it after.
    Rename {
        round: i64,
    },
    /// The name modal.
    Name {
        round: i64,
    },
    /// Opens the ephemeral V2 admin panel (admins only).
    OpenAdmin,
}

impl Action {
    pub fn custom_id(&self) -> String {
        match self {
            Action::Current => "wheel:current".to_string(),
            Action::Claim { round } => format!("wheel:claim:{round}"),
            Action::Bet { round } => format!("wheel:bet:{round}"),
            Action::BetFor { round, message } => format!("wheel:betfor:{round}:{message}"),
            Action::Unbet { round } => format!("wheel:unbet:{round}"),
            Action::RemoveSlip { round, on, message } => {
                format!("wheel:rmslip:{round}:{on}:{message}")
            }
            Action::Winner { round } => format!("wheel:winner:{round}"),
            Action::ConfirmWinner { round, on, message } => {
                format!("wheel:winok:{round}:{on}:{message}")
            }
            Action::CancelConfirm => "wheel:cancel".to_string(),
            Action::Undo { round } => format!("wheel:undo:{round}"),
            Action::Nav { season, index } => format!("wheel:nav:{season}:{index}"),
            Action::Graph { season } => format!("wheel:graph:{season}"),
            Action::Pick {
                kind,
                round,
                message,
                part,
            } => format!("wheel:pick:{}:{round}:{message}:{part}", kind.as_str()),
            Action::Refresh { message } => format!("wheel:refresh:{message}"),
            Action::Stake {
                round,
                on,
                message,
                percent,
            } => format!("wheel:stake:{round}:{on}:{message}:{percent}"),
            Action::StakeExact {
                round,
                on,
                message,
                amount,
            } => format!("wheel:exact:{round}:{on}:{message}:{amount}"),
            Action::Other { round, on, message } => format!("wheel:other:{round}:{on}:{message}"),
            Action::Amount { round, on, message } => {
                format!("wheel:amount:{round}:{on}:{message}")
            }
            Action::Reset {
                keep_options,
                season,
            } => format!("wheel:reset:{}:{season}", u8::from(*keep_options)),
            Action::NewSeason {
                keep_options,
                season,
            } => format!("wheel:newseason:{}:{season}", u8::from(*keep_options)),
            Action::Help { season } => format!("wheel:help:{season}"),
            Action::Rename { round } => format!("wheel:rename:{round}"),
            Action::Name { round } => format!("wheel:name:{round}"),
            Action::OpenAdmin => "wheel:openadmin".to_string(),
        }
    }

    /// Parses what the dispatcher passes on: the ID without the `wheel:` prefix.
    pub fn parse(action: &str) -> Option<Action> {
        let parts: Vec<&str> = action.split(':').collect();
        Some(match parts.as_slice() {
            ["current"] => Action::Current,
            ["claim", round] => Action::Claim {
                round: round.parse().ok()?,
            },
            ["bet", round] => Action::Bet {
                round: round.parse().ok()?,
            },
            ["betfor", round, message] => Action::BetFor {
                round: round.parse().ok()?,
                message: parse_nonzero_u64(message)?,
            },
            ["unbet", round] => Action::Unbet {
                round: round.parse().ok()?,
            },
            ["rmslip", round, on, message] => Action::RemoveSlip {
                round: round.parse().ok()?,
                on: parse_nonzero_u64(on)?,
                message: parse_nonzero_u64(message)?,
            },
            ["winner", round] => Action::Winner {
                round: round.parse().ok()?,
            },
            ["winok", round, on, message] => Action::ConfirmWinner {
                round: round.parse().ok()?,
                on: parse_nonzero_u64(on)?,
                message: parse_nonzero_u64(message)?,
            },
            ["cancel"] => Action::CancelConfirm,
            ["undo", round] => Action::Undo {
                round: round.parse().ok()?,
            },
            ["nav", season, index] => Action::Nav {
                season: season.parse().ok()?,
                index: index.parse().ok()?,
            },
            ["graph", season] => Action::Graph {
                season: season.parse().ok()?,
            },
            ["pick", kind, round, message, part] => Action::Pick {
                kind: PickKind::parse(kind)?,
                round: round.parse().ok()?,
                message: parse_nonzero_u64(message)?,
                part: part.parse().ok()?,
            },
            // Menus from before there could be several.
            ["pick", kind, round, message] => Action::Pick {
                kind: PickKind::parse(kind)?,
                round: round.parse().ok()?,
                message: parse_nonzero_u64(message)?,
                part: 0,
            },
            ["refresh", message] => Action::Refresh {
                message: parse_nonzero_u64(message)?,
            },
            ["stake", round, on, message, percent] => Action::Stake {
                round: round.parse().ok()?,
                on: parse_nonzero_u64(on)?,
                message: parse_nonzero_u64(message)?,
                percent: percent.parse().ok()?,
            },
            ["exact", round, on, message, amount] => Action::StakeExact {
                round: round.parse().ok()?,
                on: parse_nonzero_u64(on)?,
                message: parse_nonzero_u64(message)?,
                amount: amount.parse().ok().filter(|&a| a > 0)?,
            },
            ["other", round, on, message] => Action::Other {
                round: round.parse().ok()?,
                on: parse_nonzero_u64(on)?,
                message: parse_nonzero_u64(message)?,
            },
            ["amount", round, on, message] => Action::Amount {
                round: round.parse().ok()?,
                on: parse_nonzero_u64(on)?,
                message: parse_nonzero_u64(message)?,
            },
            ["reset", keep, season] => Action::Reset {
                keep_options: parse_flag(keep)?,
                season: season.parse().ok()?,
            },
            ["newseason", keep, season] => Action::NewSeason {
                keep_options: parse_flag(keep)?,
                season: season.parse().ok()?,
            },
            ["help", season] => Action::Help {
                season: season.parse().ok()?,
            },
            ["rename", round] => Action::Rename {
                round: round.parse().ok()?,
            },
            ["name", round] => Action::Name {
                round: round.parse().ok()?,
            },
            ["openadmin"] => Action::OpenAdmin,
            _ => return None,
        })
    }
}

/// A yes/no written as `1` or `0` in an ID.
fn parse_flag(text: &str) -> Option<bool> {
    match text {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// A Discord snowflake ID (must be non-zero so `Id::new` can never panic).
fn parse_nonzero_u64(text: &str) -> Option<u64> {
    let id = text.parse::<u64>().ok()?;
    (id != 0).then_some(id)
}

/// One round of a season, ready to show.
pub struct View<'a> {
    pub season: &'a Season,
    /// [`super::ledger::ledger`] of the season.
    pub ledger: &'a [RoundLedger],
    /// Which round: an index into `season.rounds`.
    pub index: usize,
    /// Whether the season is being played. Past seasons get no buttons.
    pub active: bool,
    pub names: &'a Names,
}

impl View<'_> {
    pub(super) fn is_latest(&self) -> bool {
        self.index + 1 == self.season.rounds.len()
    }

    /// Whether to offer "Undo Winner". See [`can_undo`].
    pub fn undoable(&self) -> bool {
        self.active && can_undo(self.season, self.index)
    }

    pub(super) fn name(&self, user: u64) -> &str {
        name(self.names, user)
    }

    /// The movie an option picked, if one is set.
    pub(super) fn movie(&self, user: u64) -> Option<&str> {
        self.season.movies.get(&user).map(String::as_str)
    }
}

/// "Alice (Alien)", or just "Alice" when no movie is set.
pub fn with_movie(name: &str, movie: Option<&str>) -> String {
    match movie {
        Some(movie) => format!("{name} ({movie})"),
        None => name.to_string(),
    }
}

pub fn name(names: &Names, user: u64) -> &str {
    names.get(&user).map_or("Unknown", String::as_str)
}

/// The buttons under a status message.
pub fn status_buttons(view: &View) -> Vec<Component> {
    let make_btn = |action: Action, label: &str, icon: &str, style| {
        button(action.custom_id(), label, style).emoji(emoji(icon))
    };
    let total_rounds = view.season.rounds.len();
    let has_nav = total_rounds > 1;
    let prev_index = view.index.saturating_sub(1);
    let next_index = (view.index + 1).min(total_rounds.saturating_sub(1));

    if !view.active {
        // Past seasons are read-only, but still allow paging through rounds and viewing the graph
        // (even on 1-round archived seasons).
        let mut nav = Vec::new();
        if has_nav {
            nav.push(
                make_btn(
                    Action::Nav {
                        season: view.season.id,
                        index: prev_index,
                    },
                    "Prev",
                    "◀️",
                    ButtonStyle::Secondary,
                )
                .disabled(view.index == 0),
            );
            nav.push(
                make_btn(
                    Action::Nav {
                        season: view.season.id,
                        index: next_index,
                    },
                    "Next",
                    "▶️",
                    ButtonStyle::Secondary,
                )
                .disabled(view.is_latest()),
            );
        }
        nav.push(make_btn(
            Action::Graph {
                season: view.season.id,
            },
            "Balance Graph",
            "📈",
            ButtonStyle::Secondary,
        ));
        return vec![buttons(nav)];
    }

    let round = view.season.rounds[view.index].id;
    let is_open = view.is_latest()
        && view.season.rounds[view.index].winner.is_none()
        && !is_season_over(view.season);
    let first = if is_open {
        vec![
            make_btn(Action::Claim { round }, "Claim", "🪙", ButtonStyle::Primary),
            make_btn(Action::Bet { round }, "Bet", "💸", ButtonStyle::Secondary),
            make_btn(
                Action::Unbet { round },
                "Remove bet",
                "↩️",
                ButtonStyle::Secondary,
            ),
            make_btn(
                Action::Winner { round },
                "Winner",
                "✨",
                ButtonStyle::Secondary,
            ),
            make_btn(Action::OpenAdmin, "Admin", "⚙️", ButtonStyle::Secondary),
        ]
    } else {
        let mut first = Vec::new();
        if !view.is_latest() {
            first.push(make_btn(
                Action::Current,
                "View Current Round",
                "🎯",
                ButtonStyle::Primary,
            ));
        }
        if view.undoable() {
            first.push(make_btn(
                Action::Undo { round },
                "Undo Winner",
                "⏪",
                ButtonStyle::Danger,
            ));
        }
        first.push(make_btn(
            Action::OpenAdmin,
            "Admin",
            "⚙️",
            ButtonStyle::Secondary,
        ));
        first
    };

    // Discord allows 5 buttons per row: Prev + Next + Balance Graph + Change Name + Help = 5.
    let mut more = Vec::new();
    if has_nav {
        more.push(
            make_btn(
                Action::Nav {
                    season: view.season.id,
                    index: prev_index,
                },
                "Prev",
                "◀️",
                ButtonStyle::Secondary,
            )
            .disabled(view.index == 0),
        );
        more.push(
            make_btn(
                Action::Nav {
                    season: view.season.id,
                    index: next_index,
                },
                "Next",
                "▶️",
                ButtonStyle::Secondary,
            )
            .disabled(view.is_latest()),
        );
    }
    more.push(make_btn(
        Action::Graph {
            season: view.season.id,
        },
        "Balance Graph",
        "📈",
        ButtonStyle::Secondary,
    ));
    more.push(make_btn(
        Action::Rename { round },
        "Change Name",
        "🏷️",
        ButtonStyle::Secondary,
    ));
    more.push(make_btn(
        Action::Help {
            season: view.season.id,
        },
        "Help",
        "❓",
        ButtonStyle::Secondary,
    ));
    vec![buttons(first), buttons(more)]
}

/// Button attached to the Claim ephemeral followup so players can jump straight into betting.
pub fn claim_followup_buttons(round: i64, message: u64) -> Vec<Component> {
    let place = button(
        Action::BetFor { round, message }.custom_id(),
        "Place a Bet",
        ButtonStyle::Primary,
    )
    .emoji(emoji("💸"));
    vec![buttons([place])]
}

/// 1-step confirmation card shown after an admin selects a winner from `PickKind::Winner`.
pub fn winner_confirmation(
    round: i64,
    round_number: i64,
    on: u64,
    winner_label: &str,
    message: u64,
    ends_season: bool,
) -> (String, Vec<Component>) {
    let detail = if ends_season {
        "This settles bets, updates balances, and ends the season (only 1 option will remain)."
    } else {
        "This settles bets, updates balances, and posts the next round."
    };
    let text = format!(
        "Confirm **{winner_label}** as the winner of **Round {round_number}**?\n\
         -# {detail}"
    );
    let confirm = button(
        Action::ConfirmWinner { round, on, message }.custom_id(),
        "Confirm Winner",
        ButtonStyle::Success,
    )
    .emoji(emoji("✅"));
    let cancel = button(
        Action::CancelConfirm.custom_id(),
        "Cancel",
        ButtonStyle::Secondary,
    );
    (text, vec![buttons([confirm, cancel])])
}

/// Options in one Discord select menu, and menus (rows) in one message.
const MENU_OPTIONS: usize = 25;
const MAX_MENUS: usize = 5;

/// The menus after Bet, Remove bet or Winner. `users` are the choices, sorted by name,
/// each with its `description` under it if one is set (the movie, or for Remove bet the
/// amount). Discord shows at most 25 in a menu, so a big wheel gets several menus, each
/// saying which names it holds; past 125 the rest are left out and the text says so.
pub fn pick_menu(
    kind: PickKind,
    round: i64,
    message: u64,
    users: &[u64],
    names: &Names,
    descriptions: &HashMap<u64, String>,
) -> (String, Vec<Component>) {
    let (title, placeholder) = match kind {
        PickKind::Place => ("Place a Bet", "Pick who to bet on"),
        PickKind::Remove => ("Remove a Bet", "Pick a bet to remove"),
        PickKind::Winner => ("Pick a Winner", "Select the winner"),
    };
    let mut sorted: Vec<u64> = users.to_vec();
    sorted.sort_by(|a, b| name(names, *a).cmp(name(names, *b)));
    let shown = sorted.len().min(MENU_OPTIONS * MAX_MENUS);
    let groups: Vec<&[u64]> = sorted[..shown].chunks(MENU_OPTIONS).collect();

    let mut rows = Vec::new();
    for (part, group) in groups.iter().enumerate() {
        let options = group
            .iter()
            .map(|&user| {
                let option = menu_option(shorten(name(names, user), 100), user.to_string());
                match descriptions.get(&user) {
                    Some(text) => option.description(shorten(text, 100)),
                    None => option,
                }
            })
            .collect::<Vec<_>>();
        // With several menus, each placeholder starts with the names it holds ("Alice … Dana:
        // pick who to bet on"), since a phone shows only the first few words of a placeholder.
        let placeholder = match (groups.len(), group.first(), group.last()) {
            (2.., Some(&first), Some(&last)) => format!(
                "{} … {}: {}",
                shorten(name(names, first), 20),
                shorten(name(names, last), 20),
                placeholder.to_lowercase()
            ),
            _ => placeholder.to_string(),
        };
        let action = Action::Pick {
            kind,
            round,
            message,
            part: part as u8,
        };
        let menu = menu(action.custom_id(), options).placeholder(placeholder);
        rows.push(menu_row(menu));
    }

    let mut content = title.to_string();
    if shown < sorted.len() {
        content.push_str(&format!(
            "\n-# Discord's menus only fit {shown} of the {} names.",
            sorted.len()
        ));
    }
    (content, rows)
}

/// The answer to a button on a status message that shows an old round: the error, and a
/// button that shows the current round on that message.
pub fn not_current(text: &str, message: u64) -> (String, Vec<Component>) {
    let refresh = button(
        Action::Refresh { message }.custom_id(),
        "View Current Round",
        ButtonStyle::Primary,
    )
    .emoji(emoji("🎯"));
    (text.to_string(), vec![buttons([refresh])])
}

/// The bet slip: a private message about betting on one option, with a button per share
/// of the player's money. It shows the odds and the player's bet as they are now, and is
/// rebuilt after every bet. `note` says what just happened.
pub fn bet_slip(
    season: &Season,
    numbers: &RoundLedger,
    user: u64,
    on: u64,
    on_name: &str,
    message: u64,
    note: Option<&str>,
) -> (String, Vec<Component>) {
    let round = season.rounds.last().map_or(0, |r| r.id);
    let mine = season
        .rounds
        .last()
        .and_then(|r| r.bets.iter().find(|b| b.by == user && b.on == on));
    let money = numbers.money(user);
    let standing = numbers.standing(user);
    let bet = standing.map_or(0, |s| s.bet);

    let mut lines = vec![format!("**Bet on {on_name}**")];
    if let Some(note) = note {
        lines.push(note.to_string());
    }
    lines.push(match numbers.rules {
        Rules::Pool if numbers.carried > 0 => format!(
            "🔒 Bets and odds are sealed until the winner is set. Carried pot: **{}**.",
            numbers.carried
        ),
        Rules::Pool => "🔒 Bets and odds are sealed until the winner is set.".to_string(),
        Rules::Classic => format!(
            "A winning bet pays ×{}.",
            numbers.options_left.len().saturating_sub(1)
        ),
    });
    // Changing a bet frees its old amount, so the cap counts the existing bet too (like the
    // buttons below do).
    let cap = numbers
        .usable(user)
        .saturating_add(mine.map_or(0, |b| b.amount));
    let betting_closed = is_season_over(season) || numbers.options_left.len() <= 1;
    let user_bets_count = season
        .rounds
        .last()
        .map_or(0, |r| r.bets.iter().filter(|b| b.by == user).count());
    let at_max_bets = !betting_closed && mine.is_none() && user_bets_count >= numbers.max_bets();

    if betting_closed || at_max_bets {
        lines.push(format!(
            "You have {money} this round and have bet {bet} of it."
        ));
    } else {
        lines.push(format!(
            "You have {money} this round and have bet {bet} of it. You can put up to {cap} on {on_name}."
        ));
    }
    if let Some(mine) = mine {
        if numbers.rules.sealed_bets() {
            lines.push(format!(
                "Your sealed bet on {on_name}: **{}**.",
                mine.amount
            ));
        } else {
            let back = numbers.result(mine, on).saturating_add(mine.amount);
            lines.push(format!(
                "Your bet on {on_name}: **{}**. If {on_name} won now, you'd get {back} back.",
                mine.amount
            ));
        }
    }
    if !betting_closed && standing.is_some_and(|s| s.under_threshold()) {
        lines.push(format!(
            "-# Bet at least {} in total ({TAX_THRESHOLD}%) to avoid the tax.",
            standing.map_or(0, |s| s.safe_bet())
        ));
    }
    if betting_closed {
        lines.push(if is_season_over(season) {
            "-# This season is complete — betting is closed.".to_string()
        } else {
            "-# Need at least 2 options on the wheel before betting.".to_string()
        });
    } else if numbers.rules == Rules::Pool {
        lines.push(
            "-# All bets are revealed and the pot is split once the winner is set.".to_string(),
        );
    }

    if at_max_bets {
        lines.push(match numbers.rules {
            Rules::Pool => {
                "-# You already have a sealed bet on another option this round — remove it first to switch."
                    .to_string()
            }
            Rules::Classic => format!(
                "-# You've reached the max of {} this round — remove another bet first.",
                count(numbers.max_bets(), "bet")
            ),
        });
    }

    let percents: &[i64] = match numbers.rules {
        Rules::Pool => &[TAX_THRESHOLD, 25, BET_CAP],
        Rules::Classic => &[TAX_THRESHOLD, 25, 50, 100],
    };
    let mut fixed_amounts = Vec::with_capacity(percents.len());
    let mut any_fixed_locked = false;
    let mut row: Vec<_> = percents
        .iter()
        .map(|&percent| {
            let amount = ((i128::from(money) * i128::from(percent) + 99) / 100)
                .clamp(0, i128::from(i64::MAX)) as i64;
            fixed_amounts.push(amount);
            let current = mine.is_some_and(|b| b.amount == amount);
            let allowed = check_bet(season, user, on, &amount.to_string()).is_ok();
            if !allowed {
                any_fixed_locked = true;
            }
            let style = if current {
                ButtonStyle::Success
            } else {
                ButtonStyle::Primary
            };
            let action = Action::Stake {
                round,
                on,
                message,
                percent,
            };
            button(action.custom_id(), format!("{percent}% · {amount}"), style)
                .disabled(current || !allowed)
        })
        .collect();
    if any_fixed_locked
        && !at_max_bets
        && cap > 0
        && !fixed_amounts.contains(&cap)
        && mine.is_none_or(|b| b.amount != cap)
        && check_bet(season, user, on, &cap.to_string()).is_ok()
        && row.len() < 4
    {
        row.push(button(
            Action::StakeExact {
                round,
                on,
                message,
                amount: cap,
            }
            .custom_id(),
            format!("Max · {cap}"),
            ButtonStyle::Primary,
        ));
    }
    row.push(
        button(
            Action::Other { round, on, message }.custom_id(),
            "Other amount…",
            ButtonStyle::Secondary,
        )
        .disabled(betting_closed || at_max_bets),
    );

    let mut nav_row = vec![
        button(
            Action::BetFor { round, message }.custom_id(),
            "Another Option",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔀"))
        .disabled(betting_closed),
    ];
    if mine.is_some() {
        nav_row.push(
            button(
                Action::RemoveSlip { round, on, message }.custom_id(),
                "Remove Bet",
                ButtonStyle::Danger,
            )
            .emoji(emoji("↩️"))
            .disabled(betting_closed),
        );
    }

    (lines.join("\n"), vec![buttons(row), buttons(nav_row)])
}

/// The modal asking how much to bet. `existing` is the player's current bet on this option.
pub fn amount_modal(
    round: i64,
    on: u64,
    message: u64,
    on_name: &str,
    money: i64,
    max: i64,
    existing: i64,
) -> Modal {
    // Discord allows 45 characters in a label and 100 in a placeholder.
    let label = shorten(&format!("Amount (up to {max})"), 45);
    let placeholder = shorten(
        &format!("A number like 50, or a share of your {money} like 25%"),
        100,
    );
    let mut input = TextBox::short("amount")
        .placeholder(placeholder)
        .required(true);
    if existing > 0 {
        input = input.value(existing.to_string());
    }
    let title = shorten(&format!("Bet on {on_name}"), 45);
    Modal::new(Action::Amount { round, on, message }.custom_id(), title).input(label, input)
}

/// The longest name a player can choose, in characters.
pub const MAX_CHOSEN_NAME: usize = 32;

/// The modal to change your name on the wheel. `current` is the name you chose before.
pub fn name_modal(round: i64, current: Option<&str>) -> Modal {
    let mut input = TextBox::short("name")
        .placeholder("Leave empty to use your Discord name")
        .max_length(MAX_CHOSEN_NAME as u16)
        .required(false);
    if let Some(current) = current {
        input = input.value(current);
    }
    Modal::new(Action::Name { round }.custom_id(), "Change your name")
        .input("Name on the wheel", input)
}

/// Checks a name typed in the name modal. `None` means back to the Discord name.
pub fn clean_name(input: &str) -> Result<Option<String>, String> {
    clean_text(input, MAX_CHOSEN_NAME, "name", "Names")
}

/// The longest movie title an admin can set, in characters. Discord's menus show it under
/// the name and allow 100 there.
pub const MAX_MOVIE: usize = 100;

/// Checks a movie title from `/wheel add` or `/wheel movie`. `None` means no movie.
pub fn clean_movie(input: &str) -> Result<Option<String>, String> {
    clean_text(input, MAX_MOVIE, "movie title", "Movie titles")
}

/// Collapses spaces and checks the length and the characters. `what` and `plural` name the
/// text in the error messages.
fn clean_text(input: &str, max: usize, what: &str, plural: &str) -> Result<Option<String>, String> {
    let text = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return Ok(None);
    }
    if text.chars().count() > max {
        return Err(format!(
            "That {what} is too long: {max} characters at most."
        ));
    }
    // These are also used in messages, where these would make mentions or code.
    if text.contains(['@', '<', '>', '`']) || text.chars().any(char::is_control) {
        return Err(format!("{plural} can't contain @, <, > or `."));
    }
    Ok(Some(text))
}

/// What the Help button says: how to play, under the season's rules.
pub fn help_text(rules: Rules) -> String {
    let claim_line = match rules {
        Rules::Pool => format!(
            "- **Starting balance & Claim**: you start the season with {STARTING_BALANCE} on your first round, and **Claim** gives you {CLAIM} once every round."
        ),
        Rules::Classic => format!("- **Claim** gives you {CLAIM} once every round."),
    };
    let bet_line = match rules {
        Rules::Pool => format!(
            "- **Bet** on 1 option per round: pick an option, then a share of your money, or type an amount like `50` under Other amount. Your bet can be at most {BET_CAP}% of your money. Bets and odds stay **sealed** until an admin sets the winner. Betting on the same option again changes that bet, and **Remove bet** takes it back while the round is open."
        ),
        Rules::Classic => "- **Bet** on the options you think will win: pick an option, then a share of your money, or type an amount like `50` under Other amount. The bet slip shows what the option pays right now. You can bet on up to half of the options left. Betting on the same option again changes that bet, and **Remove bet** takes it back while the round is open.".to_string(),
    };
    let payouts = match rules {
        Rules::Pool => {
            "- **The pot**: all bets of a round, and the taxes, go into one pot. When an admin sets the winner, all bets are revealed and everyone who bet on it shares the pot by how much they bet. The fewer people back an option, the more it pays. If nobody bet on the winner, the pot carries over to the next round."
        }
        Rules::Classic => {
            "- **Payouts**: a winning bet pays its amount × (options left − 1). A losing bet is lost."
        }
    };
    let tax = match rules {
        Rules::Pool => " That tax goes into the pot.",
        Rules::Classic => "",
    };
    let short = match rules {
        Rules::Pool => format!(
            "Each round: press **Claim**, then **Bet** {TAX_THRESHOLD}–{BET_CAP}% of your money on 1 option. Bets stay sealed until the winner is set, and winners share the pot."
        ),
        Rules::Classic => format!(
            "Each round: press **Claim**, then **Bet** at least {TAX_THRESHOLD}% of your money on who you think wins. Winning bets pay out, losing ones are lost."
        ),
    };
    format!(
        "**How the movie wheel works**
{short}

{claim_line}
{bet_line}
- **Bet at least {TAX_THRESHOLD}%** of your money every round. Otherwise you lose 3% of your money for every missing percentage point when the round ends, up to 30%.{tax}
{payouts}
- **Change Name** sets the name the wheel shows for you; leave it empty to go back to your Discord name.
- An option leaves the wheel once it has won. Once only 1 option remains, betting ends automatically and the season is complete. Admins manage players, movies, bets, and seasons in `/wheel admin` (or the ⚙️ Admin button)."
    )
}

/// What an admin types in the confirm modal to start a new season.
pub const CONFIRM_WORD: &str = "START";

/// The modal that confirms a new season. Typing a word makes a double press harmless.
pub fn new_season_modal(keep_options: bool, season: i64) -> Modal {
    let input = TextBox::short("confirm")
        .placeholder(CONFIRM_WORD)
        .max_length(20)
        .required(true);
    let action = Action::NewSeason {
        keep_options,
        season,
    };
    Modal::new(action.custom_id(), "Start a new season?")
        .input(format!("Type {CONFIRM_WORD} to end this season"), input)
}

/// Whether the text typed in the confirm modal is [`CONFIRM_WORD`], in any case.
pub fn confirmed(input: &str) -> bool {
    input.trim().eq_ignore_ascii_case(CONFIRM_WORD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::wheel::ledger::{Bet, Round, ledger};

    fn names() -> Names {
        [(1, "Alice"), (2, "Bob"), (3, "Charlie"), (4, "Dana")]
            .into_iter()
            .map(|(id, name)| (id, name.to_string()))
            .collect()
    }

    fn bet(by: u64, on: u64, amount: i64) -> Bet {
        Bet { by, on, amount }
    }

    #[test]
    fn undo_only_while_the_next_round_has_no_bets() {
        let mut season = Season {
            id: 1,
            number: 1,
            rules: Default::default(),
            options: vec![1, 2, 3],
            movies: Default::default(),
            rounds: vec![
                Round {
                    id: 1,
                    number: 1,
                    winner: Some(2),
                    ..Round::default()
                },
                Round {
                    id: 2,
                    number: 2,
                    claims: vec![1],
                    ..Round::default()
                },
            ],
        };
        let labels = |season: &Season, index, active| {
            let names = names();
            let numbers = ledger(season);
            let view = View {
                season,
                ledger: &numbers,
                index,
                active,
                names: &names,
            };
            let rows = serde_json::to_value(status_buttons(&view)).unwrap();
            rows.as_array()
                .unwrap()
                .iter()
                .flat_map(|row| row["components"].as_array().unwrap().clone())
                .map(|b| b["label"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(&season, 0, true),
            [
                "View Current Round",
                "Undo Winner",
                "Admin",
                "Prev",
                "Next",
                "Balance Graph",
                "Change Name",
                "Help"
            ]
        );
        assert_eq!(
            labels(&season, 1, true),
            [
                "Claim",
                "Bet",
                "Remove bet",
                "Winner",
                "Admin",
                "Prev",
                "Next",
                "Balance Graph",
                "Change Name",
                "Help"
            ]
        );
        // Past multi-round seasons still get read-only navigation + graph controls.
        assert_eq!(labels(&season, 0, false), ["Prev", "Next", "Balance Graph"]);
        season.rounds[1].bets.push(bet(1, 1, 10));
        assert_eq!(
            labels(&season, 0, true),
            [
                "View Current Round",
                "Admin",
                "Prev",
                "Next",
                "Balance Graph",
                "Change Name",
                "Help"
            ]
        );

        // Final resolved round of a completed season (only 1 option remains, no next round):
        // no Claim/Bet/Winner buttons, no View Current Round, and Undo Winner stays available.
        let complete = Season {
            id: 2,
            number: 2,
            rules: Rules::Pool,
            options: vec![1, 2],
            movies: Default::default(),
            rounds: vec![Round {
                id: 10,
                number: 1,
                winner: Some(2),
                claims: vec![1, 2],
                bets: vec![bet(1, 2, 60)],
            }],
        };
        assert_eq!(
            labels(&complete, 0, true),
            [
                "Undo Winner",
                "Admin",
                "Balance Graph",
                "Change Name",
                "Help"
            ]
        );
    }

    #[test]
    fn help_fits_a_message() {
        for rules in [Rules::Classic, Rules::Pool] {
            assert!(help_text(rules).len() < 2000);
        }
        assert!(help_text(Rules::Pool).contains("pot"));
        assert!(help_text(Rules::Pool).contains("sealed"));
        assert!(help_text(Rules::Pool).contains(&STARTING_BALANCE.to_string()));
        assert!(!help_text(Rules::Classic).contains("pot"));
    }

    #[test]
    fn action_round_trip() {
        for action in [
            Action::Current,
            Action::Claim { round: 3 },
            Action::Bet { round: 3 },
            Action::BetFor {
                round: 3,
                message: 99,
            },
            Action::Unbet { round: 3 },
            Action::RemoveSlip {
                round: 3,
                on: 7,
                message: 99,
            },
            Action::Winner { round: 3 },
            Action::ConfirmWinner {
                round: 3,
                on: 7,
                message: 99,
            },
            Action::CancelConfirm,
            Action::Undo { round: 3 },
            Action::Nav {
                season: 4,
                index: 2,
            },
            Action::Graph { season: 4 },
            Action::Pick {
                kind: PickKind::Remove,
                round: 3,
                message: 99,
                part: 4,
            },
            Action::Refresh { message: u64::MAX },
            Action::Amount {
                round: 3,
                on: 7,
                message: 99,
            },
            Action::Reset {
                keep_options: true,
                season: 4,
            },
            Action::Reset {
                keep_options: false,
                season: 0,
            },
            Action::NewSeason {
                keep_options: true,
                season: 4,
            },
            Action::Help { season: 4 },
            Action::Rename { round: 3 },
            Action::Name { round: 3 },
            Action::OpenAdmin,
            Action::Stake {
                round: 3,
                on: u64::MAX,
                message: u64::MAX,
                percent: 25,
            },
            Action::Other {
                round: 3,
                on: 7,
                message: 99,
            },
        ] {
            let id = action.custom_id();
            assert!(id.len() <= 100, "{id}");
            let rest = id.strip_prefix("wheel:").unwrap();
            assert_eq!(Action::parse(rest), Some(action));
        }
        assert_eq!(Action::parse("pick:steal:1:2"), None);
        // Menus from before there were several menus.
        assert_eq!(
            Action::parse("pick:place:1:2"),
            Some(Action::Pick {
                kind: PickKind::Place,
                round: 1,
                message: 2,
                part: 0,
            })
        );
        assert_eq!(Action::parse("claim"), None);
        // Reset buttons from before the confirm modal carry no season.
        assert_eq!(Action::parse("reset:1"), None);
        // Zero Discord snowflake IDs must be rejected before Id::new().
        assert_eq!(Action::parse("refresh:0"), None);
        assert_eq!(Action::parse("pick:place:1:0:0"), None);
        assert_eq!(Action::parse("pick:place:1:0"), None);
        assert_eq!(Action::parse("stake:1:0:99:25"), None);
        assert_eq!(Action::parse("stake:1:7:0:25"), None);
        assert_eq!(Action::parse("other:1:0:99"), None);
        assert_eq!(Action::parse("other:1:7:0"), None);
        assert_eq!(Action::parse("amount:1:0:99"), None);
        assert_eq!(Action::parse("amount:1:7:0"), None);
    }

    #[test]
    fn big_wheels_get_several_menus() {
        let users: Vec<u64> = (1..=130).collect();
        let names: Names = users.iter().map(|&u| (u, format!("P{u:03}"))).collect();
        let (text, rows) = pick_menu(PickKind::Place, 3, 99, &users, &names, &HashMap::new());
        let rows = serde_json::to_value(rows).unwrap();
        let menus: Vec<&serde_json::Value> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| &row["components"][0])
            .collect();
        assert_eq!(menus.len(), 5);
        let sizes: Vec<usize> = menus
            .iter()
            .map(|m| m["options"].as_array().unwrap().len())
            .collect();
        assert_eq!(sizes, [25, 25, 25, 25, 25]);
        // Every menu has its own ID, and they all parse.
        let ids: Vec<&str> = menus
            .iter()
            .map(|m| m["custom_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids[0], "wheel:pick:place:3:99:0");
        assert_eq!(ids[4], "wheel:pick:place:3:99:4");
        assert_eq!(
            menus[1]["placeholder"].as_str().unwrap(),
            "P026 … P050: pick who to bet on"
        );
        assert!(text.contains("only fit 125 of the 130"), "{text}");

        // A small wheel: one menu, no note, and the movies under the names.
        let movies = HashMap::from([(2, "Alien".to_string())]);
        let (text, rows) = pick_menu(PickKind::Winner, 3, 99, &users[..3], &names, &movies);
        assert_eq!(text, "Pick a Winner");
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        let menu = &rows[0]["components"][0];
        assert_eq!(menu["placeholder"], "Select the winner");
        assert_eq!(menu["options"][1]["description"], "Alien");
        assert!(menu["options"][0].get("description").is_none());
    }

    #[test]
    fn new_season_needs_the_word() {
        assert!(confirmed("START"));
        assert!(confirmed(" start "));
        assert!(!confirmed(""));
        assert!(!confirmed("STAR"));
    }

    #[test]
    fn bet_slip_sealed_pool_hides_other_bets_and_enforces_one_option() {
        // Pool rules: Alice (1) claimed (500 + 100 = 600) and bet 120 on Bob (2);
        // Charlie (3) claimed (600) and bet 240 on Dana (4).
        let season = Season {
            id: 1,
            number: 2,
            rules: Rules::Pool,
            options: vec![1, 2, 3, 4],
            movies: Default::default(),
            rounds: vec![Round {
                id: 5,
                number: 1,
                claims: vec![1, 3],
                bets: vec![bet(1, 2, 120), bet(3, 4, 240)],
                ..Round::default()
            }],
        };
        let numbers = ledger(&season);
        let (text, rows) = bet_slip(&season, &numbers[0], 1, 2, "Bob", 99, Some("✅ Bet 120."));
        assert!(text.contains("✅ Bet 120."), "{text}");
        assert!(text.contains("sealed until the winner is set"), "{text}");
        // Must NEVER leak live odds, other players' bets (240), or the live pot (360).
        assert!(!text.contains("×"), "{text}");
        assert!(!text.contains("240"), "{text}");
        assert!(!text.contains("360"), "{text}");
        assert!(!text.contains("you'd get"), "{text}");
        assert!(text.contains(
            "You have 600 this round and have bet 120 of it. You can put up to 300 on Bob."
        ));
        assert!(text.contains("Your sealed bet on Bob: **120**."), "{text}");
        let rows = serde_json::to_value(rows).unwrap();
        let buttons = rows[0]["components"].as_array().unwrap();
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            ["10% · 60", "25% · 150", "50% · 300", "Other amount…"]
        );
        let disabled: Vec<bool> = buttons
            .iter()
            .map(|b| b["disabled"].as_bool().unwrap_or(false))
            .collect();
        // Changing the bet on Bob frees its 120, so even 50% (300) fits under the cap.
        assert_eq!(disabled, [false, false, false, false]);
        // Second row includes Another Option + Remove Bet since Alice has a bet on Bob.
        let nav_labels: Vec<&str> = rows[1]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(nav_labels, ["Another Option", "Remove Bet"]);

        // On Dana, Alice already used her 1 sealed bet on Bob: all stake buttons & Other amount
        // are locked, no contradictory "You can put up to" hint is shown, and Charlie's 240 bet
        // on Dana is NOT revealed.
        let (text, rows) = bet_slip(&season, &numbers[0], 1, 4, "Dana", 99, None);
        assert!(text.contains("already have a sealed bet"), "{text}");
        assert!(
            !text.contains("You can put up to"),
            "bet_slip must not contradict at_max_bets lock: {text}"
        );
        assert!(!text.contains("240"), "{text}");
        assert!(!text.contains("×"), "{text}");
        assert!(!text.contains("Your sealed bet on"), "{text}");
        let rows = serde_json::to_value(rows).unwrap();
        let disabled: Vec<bool> = rows[0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["disabled"].as_bool().unwrap_or(false))
            .collect();
        assert_eq!(disabled, [true, true, true, true]);
        let nav_labels: Vec<&str> = rows[1]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap())
            .collect();
        assert_eq!(nav_labels, ["Another Option"]);

        // Unbacked option Alice also gives no "nobody has bet yet" hint.
        let (text, _) = bet_slip(&season, &numbers[0], 1, 1, "Alice", 99, None);
        assert!(!text.contains("Nobody has bet"), "{text}");
        assert!(!text.contains("whole pot"), "{text}");

        // Closed / 1-option trailing round: must NOT falsely claim user already has a bet on
        // another option, and must disable Other amount / Another Option / Remove Bet even when
        // the user had a pre-existing bet on `on`.
        let closed = Season {
            id: 2,
            number: 3,
            rules: Rules::Pool,
            options: vec![1, 2],
            movies: Default::default(),
            rounds: vec![
                Round {
                    id: 10,
                    number: 1,
                    winner: Some(1),
                    claims: vec![1, 2],
                    bets: vec![],
                },
                Round {
                    id: 11,
                    number: 2,
                    winner: None,
                    claims: vec![1, 2],
                    bets: vec![bet(1, 2, 100)],
                },
            ],
        };
        let closed_ledgers = ledger(&closed);
        // Bob has no bets on the closed round: must say season is complete, not "already have a sealed bet".
        let (bob_text, bob_rows) = bet_slip(&closed, &closed_ledgers[1], 2, 2, "Bob", 99, None);
        assert!(bob_text.contains("season is complete"), "{bob_text}");
        assert!(
            !bob_text.contains("already have a sealed bet"),
            "false at_max_bets on closed round: {bob_text}"
        );
        assert!(!bob_text.contains("You can put up to"), "{bob_text}");
        let bob_rows = serde_json::to_value(bob_rows).unwrap();
        for row in bob_rows.as_array().unwrap() {
            for btn in row["components"].as_array().unwrap() {
                assert!(
                    btn["disabled"].as_bool().unwrap_or(false),
                    "all buttons must be disabled on closed round: {btn}"
                );
            }
        }
        // Alice has an existing bet on Bob on the closed round: Other amount and Remove Bet are disabled too.
        let (alice_text, alice_rows) = bet_slip(&closed, &closed_ledgers[1], 1, 2, "Bob", 99, None);
        assert!(alice_text.contains("season is complete"), "{alice_text}");
        let alice_rows = serde_json::to_value(alice_rows).unwrap();
        for row in alice_rows.as_array().unwrap() {
            for btn in row["components"].as_array().unwrap() {
                assert!(
                    btn["disabled"].as_bool().unwrap_or(false),
                    "all buttons must be disabled when season is complete: {btn}"
                );
            }
        }
    }

    #[test]
    fn bet_slip_classic_shows_multiplier_and_multi_bet_max() {
        let season = Season {
            id: 1,
            number: 1,
            rules: Rules::Classic,
            options: vec![1, 2, 3, 4],
            movies: Default::default(),
            rounds: vec![Round {
                id: 5,
                number: 1,
                claims: vec![1, 1],
                bets: vec![bet(1, 2, 120)],
                ..Round::default()
            }],
        };
        let numbers = ledger(&season);
        let (text, _) = bet_slip(&season, &numbers[0], 1, 2, "Bob", 99, None);
        assert!(text.contains("A winning bet pays ×3."), "{text}");
        assert!(
            text.contains("Your bet on Bob: **120**. If Bob won now, you'd get 480 back."),
            "{text}"
        );

        // On Dana (2nd option), Alice has 80 remaining out of 200 -> 50% (100) and 100% (200)
        // are locked, while 10% (20) and 25% (50) stay enabled.
        let (_, rows) = bet_slip(&season, &numbers[0], 1, 4, "Dana", 99, None);
        let rows = serde_json::to_value(rows).unwrap();
        let disabled: Vec<bool> = rows[0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["disabled"].as_bool().unwrap_or(false))
            .collect();
        assert_eq!(disabled, [false, false, true, true, false]);
    }

    #[test]
    fn chosen_names_are_checked() {
        assert_eq!(
            clean_name("  Movie   Buff "),
            Ok(Some("Movie Buff".to_string()))
        );
        assert_eq!(clean_name("   "), Ok(None));
        assert_eq!(clean_name("🎬 Ünïcødé"), Ok(Some("🎬 Ünïcødé".to_string())));
        assert!(clean_name(&"x".repeat(MAX_CHOSEN_NAME + 1)).is_err());
        assert!(clean_name(&"é".repeat(MAX_CHOSEN_NAME)).is_ok());
        assert!(clean_name("@everyone").is_err());
        assert!(clean_name("<@123>").is_err());
    }

    #[test]
    fn movie_titles_are_checked() {
        assert_eq!(
            clean_movie(" The  Thing (1982) "),
            Ok(Some("The Thing (1982)".to_string()))
        );
        assert_eq!(clean_movie(""), Ok(None));
        assert!(clean_movie(&"x".repeat(MAX_MOVIE)).is_ok());
        assert!(clean_movie(&"x".repeat(MAX_MOVIE + 1)).is_err());
        assert!(clean_movie("<@&1>").is_err());
        assert_eq!(with_movie("Alice", Some("Alien")), "Alice (Alien)");
        assert_eq!(with_movie("Alice", None), "Alice");
    }

    #[test]
    fn status_buttons_have_unique_custom_ids_across_views() {
        let season = Season {
            id: 7,
            number: 3,
            rules: Rules::Pool,
            options: vec![1, 2, 3],
            movies: Default::default(),
            rounds: vec![
                Round {
                    id: 10,
                    number: 1,
                    winner: Some(1),
                    claims: vec![1, 2],
                    bets: vec![bet(1, 2, 20)],
                },
                Round {
                    id: 11,
                    number: 2,
                    winner: Some(2),
                    claims: vec![1, 2],
                    bets: vec![bet(2, 3, 20)],
                },
                Round {
                    id: 12,
                    number: 3,
                    winner: None,
                    claims: vec![1],
                    bets: vec![],
                },
            ],
        };
        let numbers = ledger(&season);
        let names = HashMap::new();
        for active in [true, false] {
            for index in 0..season.rounds.len() {
                let view = View {
                    season: &season,
                    ledger: &numbers,
                    index,
                    active,
                    names: &names,
                };
                let rows = status_buttons(&view);
                let json = serde_json::to_value(&rows).unwrap();
                let mut seen = std::collections::HashSet::new();
                for row in json.as_array().unwrap() {
                    let comps = row["components"].as_array().unwrap();
                    assert!(comps.len() <= 5, "row exceeds 5 buttons: {comps:?}");
                    for comp in comps {
                        let id = comp["custom_id"].as_str().unwrap().to_string();
                        assert!(seen.insert(id.clone()), "duplicate custom_id {id}");
                    }
                }
            }
        }
    }
}
