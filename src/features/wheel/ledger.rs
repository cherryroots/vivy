//! The money: who has how much in each round. Pure functions over plain values, no
//! Discord or database, so every rule is tested here.
//!
//! The rules:
//!
//! - Under pool rules, every player starts with 500 in their first round of the season.
//! - Every round a player can claim 100.
//! - When a round with at least 2 options left is over, a player who bet less than 10% of
//!   their money loses 3% of it per missing percentage point (up to 30%).
//! - Under pool rules, a player can bet on at most 1 option per round, up to 50% of their
//!   money (rounded up), and bets stay sealed until a winner is set. Under classic rules, a
//!   player can bet on up to half of the options left (rounded up), with public bets and no
//!   50% cap.
//! - Payouts depend on the season's [`Rules`]. Classic (voltgpt's): a winning bet pays
//!   `amount × (options − 1)`, where options are the wheel options left in that round.
//!   Pool: every bet and tax of the round goes into a pot, which the bets on the winner
//!   share by stake. Either way a losing bet loses its amount.
//! - Once only 1 option remains on the wheel (after at least one resolved round), betting
//!   and tax end automatically.
//! - Integer division truncates, as in Go.
//!
//! Balances are never stored. [`ledger`] folds over the rounds once and returns everything
//! the status picture, the bet checks and the chat tool need.

use std::collections::HashMap;

/// What a player gets for claiming.
pub const CLAIM: i64 = 100;
/// Pool rules: starting balance granted once, on the first round a player joins a season.
pub const STARTING_BALANCE: i64 = 500;
/// Players who bet less than this percentage of their money are taxed.
pub const TAX_THRESHOLD: i64 = 10;
/// Pool rules: a player's bets in one round add up to at most this percentage of their
/// money, so one bad round can't knock anyone out.
pub const BET_CAP: i64 = 50;

/// A bet as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Bet {
    pub by: u64,
    pub on: u64,
    pub amount: i64,
}

/// A round as stored.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Round {
    pub id: i64,
    /// 1, 2, 3, ... within the season.
    pub number: i64,
    pub winner: Option<u64>,
    pub claims: Vec<u64>,
    pub bets: Vec<Bet>,
}

/// How a season pays out winning bets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rules {
    /// voltgpt's: a winning bet pays `amount × (options − 1)`, however many people picked
    /// the same option. Seasons from before pool betting keep these.
    #[default]
    Classic,
    /// Every bet and tax of the round goes into a pot, and the bets on the winner share it
    /// by stake: favourites pay little, long shots a lot. A pot nobody won carries over to
    /// the next round.
    Pool,
}

impl Rules {
    /// The name stored in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Rules::Classic => "classic",
            Rules::Pool => "pool",
        }
    }

    pub fn parse(text: &str) -> Option<Rules> {
        match text {
            "classic" => Some(Rules::Classic),
            "pool" => Some(Rules::Pool),
            _ => None,
        }
    }

    /// Balance granted to a player on the first round they participate in a season.
    pub fn starting_balance(self) -> i64 {
        match self {
            Rules::Classic => 0,
            Rules::Pool => STARTING_BALANCE,
        }
    }

    /// Whether bets, per-option totals, and live pot/odds stay hidden while a round is open.
    pub fn sealed_bets(self) -> bool {
        matches!(self, Rules::Pool)
    }
}

/// Whether bets and live pot/odds for `round` are hidden from players.
/// Under Pool rules, bets stay sealed until a winner is set.
pub fn is_sealed(rules: Rules, round: &Round) -> bool {
    rules.sealed_bets() && round.winner.is_none()
}

/// A season: the wheel options and the rounds so far, oldest first.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Season {
    pub id: i64,
    /// Which season of the server this is, counting from 1.
    pub number: i64,
    pub rules: Rules,
    pub options: Vec<u64>,
    /// The movie each option picked, for those that have one set.
    pub movies: HashMap<u64, String>,
    pub rounds: Vec<Round>,
}

/// One player in one round.
#[derive(Debug, Clone, PartialEq)]
pub struct Standing {
    pub user: u64,
    /// Money at the start of the round, with this round's claim.
    pub money: i64,
    /// The total of this round's bets.
    pub bet: i64,
    /// `bet` as a percentage of `money`, truncated.
    pub bet_percent: i64,
    /// Lost to the tax when the round ends.
    pub tax: i64,
    /// Won (positive) or lost (negative) on bets when the round ends. 0 without a winner.
    pub payout: i64,
}

impl Standing {
    pub fn under_threshold(&self) -> bool {
        self.bet_percent < TAX_THRESHOLD
    }

    /// Money after the round: tax taken, bets paid out.
    pub fn after(&self) -> i64 {
        self.money
            .saturating_sub(self.tax)
            .saturating_add(self.payout)
    }

    /// The smallest total bet that avoids the tax: [`TAX_THRESHOLD`]% of the money, rounded
    /// up.
    pub fn safe_bet(&self) -> i64 {
        if self.money <= 0 {
            return 0;
        }
        let raw = (i128::from(self.money) * i128::from(TAX_THRESHOLD) + 99) / 100;
        raw.clamp(0, i128::from(i64::MAX)) as i64
    }
}

/// One round's numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct RoundLedger {
    pub number: i64,
    pub rules: Rules,
    /// The options that hadn't won before this round, in option order.
    pub options_left: Vec<u64>,
    /// Every player of the season, in the order they first played.
    pub standings: Vec<Standing>,
    /// The total bet on each option this round.
    pub totals: HashMap<u64, i64>,
    /// Pool rules: what earlier rounds left in the pot because nobody won it.
    pub carried: i64,
    /// Pool rules: the pot if the round ended now: `carried`, this round's bets and the
    /// taxes. 0 under classic rules.
    pub pot: i64,
}

impl RoundLedger {
    /// The total bet on `option` this round.
    pub fn total_on(&self, option: u64) -> i64 {
        self.totals.get(&option).copied().unwrap_or(0)
    }

    /// What a bet wins (positive) or loses (negative) if `winner` wins.
    pub fn result(&self, bet: &Bet, winner: u64) -> i64 {
        if bet.on != winner {
            return bet.amount.saturating_neg();
        }
        match self.rules {
            Rules::Classic => {
                let mult = (self.options_left.len() as i128 - 1).max(0);
                (i128::from(bet.amount) * mult).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                    as i64
            }
            // In i128 so a big pot times a big bet can't overflow; the share fits back in
            // i64 because it is at most the pot.
            Rules::Pool => {
                let total = self.total_on(winner);
                if total <= 0 {
                    return 0;
                }
                let share = i128::from(self.pot) * i128::from(bet.amount) / i128::from(total);
                (share - i128::from(bet.amount)).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                    as i64
            }
        }
    }

    /// Pool rules: what a bet on `option` gets back per 1 bet if the round ended now, its
    /// stake included. `None` under classic rules or when nobody bet on it yet.
    pub fn odds(&self, option: u64) -> Option<f64> {
        let total = self.total_on(option);
        (self.rules == Rules::Pool && total > 0).then_some(self.pot as f64 / total as f64)
    }

    pub fn standing(&self, user: u64) -> Option<&Standing> {
        self.standings.iter().find(|s| s.user == user)
    }

    /// Money at the start of the round; 0 for someone who never played.
    pub fn money(&self, user: u64) -> i64 {
        self.standing(user).map_or(0, |s| s.money)
    }

    /// What `user` can still bet this round: the rest of their money under classic rules,
    /// the rest of [`BET_CAP`]% of it under pool rules. The cap rounds up like a typed
    /// percentage does, so "50%" always fits.
    pub fn usable(&self, user: u64) -> i64 {
        let Some(s) = self.standing(user) else {
            return 0;
        };
        let limit = match self.rules {
            Rules::Classic => s.money,
            Rules::Pool => {
                if s.money <= 0 {
                    0
                } else {
                    let raw = (i128::from(s.money) * i128::from(BET_CAP) + 99) / 100;
                    raw.clamp(0, i128::from(i64::MAX)) as i64
                }
            }
        };
        limit.saturating_sub(s.bet).max(0)
    }

    /// How many options one player may bet on this round.
    ///
    /// Returns 0 when fewer than 2 options remain (not a betting round). Under Pool rules,
    /// players place 1 sealed pick per round; under Classic rules, up to half of the options
    /// left rounded up.
    pub fn max_bets(&self) -> usize {
        if self.options_left.len() <= 1 {
            return 0;
        }
        match self.rules {
            Rules::Classic => self.options_left.len().div_ceil(2),
            Rules::Pool => 1,
        }
    }
}

/// Everyone who claimed or bet in the season, in the order they first did.
pub fn players(season: &Season) -> Vec<u64> {
    let mut players = Vec::new();
    for round in &season.rounds {
        for user in round.claims.iter().chain(round.bets.iter().map(|b| &b.by)) {
            if !players.contains(user) {
                players.push(*user);
            }
        }
    }
    players
}

/// For each player, the first round index in which they claimed or bet.
pub fn first_round(season: &Season) -> HashMap<u64, usize> {
    let mut joined = HashMap::new();
    for (index, round) in season.rounds.iter().enumerate() {
        for &user in round.claims.iter().chain(round.bets.iter().map(|b| &b.by)) {
            joined.entry(user).or_insert(index);
        }
    }
    joined
}

/// Every user the season mentions: options, players and winners, each once.
pub fn users(season: &Season) -> Vec<u64> {
    let mut users = season.options.clone();
    users.extend(players(season));
    users.extend(season.rounds.iter().filter_map(|r| r.winner));
    let mut seen = Vec::new();
    users.retain(|u| {
        let new = !seen.contains(u);
        seen.push(*u);
        new
    });
    users
}

/// Whether the winner of round `index` can be undone: either it is the round before the
/// latest open round (and nobody has bet in the latest round yet), or it is the final
/// resolved round of a completed season (no next round was opened).
pub fn can_undo(season: &Season, index: usize) -> bool {
    let rounds = &season.rounds;
    let Some(round) = rounds.get(index) else {
        return false;
    };
    if round.winner.is_none() {
        return false;
    }
    match rounds.get(index + 1) {
        Some(next) => index + 2 == rounds.len() && next.winner.is_none() && next.bets.is_empty(),
        None => true,
    }
}

/// Index of the round whose winner can currently be undone, if any.
pub fn undoable_round(season: &Season) -> Option<usize> {
    let len = season.rounds.len();
    if let Some(last) = len.checked_sub(1)
        && can_undo(season, last)
    {
        return Some(last);
    }
    if let Some(prev) = len.checked_sub(2)
        && can_undo(season, prev)
    {
        return Some(prev);
    }
    None
}

/// The options that hadn't won before round `index`.
fn options_left(season: &Season, index: usize) -> Vec<u64> {
    let won: Vec<u64> = season.rounds[..index]
        .iter()
        .filter_map(|r| r.winner)
        .collect();
    season
        .options
        .iter()
        .copied()
        .filter(|o| !won.contains(o))
        .collect()
}

/// The numbers of every round of the season, oldest first.
pub fn ledger(season: &Season) -> Vec<RoundLedger> {
    let players = players(season);
    let joined = first_round(season);
    let starting = season.rules.starting_balance();
    let mut carried: HashMap<u64, i64> = HashMap::new();
    // Pool rules: what is left in the pot for the next round.
    let mut carried_pot = 0;
    let mut result = Vec::new();
    for (index, round) in season.rounds.iter().enumerate() {
        let mut totals: HashMap<u64, i64> = HashMap::new();
        for bet in &round.bets {
            let entry = totals.entry(bet.on).or_default();
            *entry = entry.saturating_add(bet.amount);
        }
        let left = options_left(season, index);
        let betting_open = left.len() > 1;
        let mut numbers = RoundLedger {
            number: round.number,
            rules: season.rules,
            options_left: left,
            standings: Vec::new(),
            totals,
            carried: 0,
            pot: 0,
        };

        // Money, bets and tax first: under pool rules the payouts depend on everyone's tax.
        for &user in &players {
            let claims = round.claims.iter().filter(|&&c| c == user).count() as i64;
            let base = if joined.get(&user) == Some(&index) {
                starting
            } else {
                carried.get(&user).copied().unwrap_or(0)
            };
            let money = base.saturating_add(CLAIM.saturating_mul(claims));
            let bet: i64 = round
                .bets
                .iter()
                .filter(|b| b.by == user)
                .fold(0i64, |acc, b| acc.saturating_add(b.amount));
            let bet_percent = if money > 0 {
                (i128::from(bet) * 100 / i128::from(money))
                    .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
            } else {
                0
            };
            // No tax when fewer than 2 options remain (not a betting round).
            let tax = if betting_open && money > 0 && bet_percent < TAX_THRESHOLD {
                let raw =
                    i128::from(money) * 3 * (i128::from(TAX_THRESHOLD) - i128::from(bet_percent))
                        / 100;
                raw.clamp(0, i128::from(i64::MAX)) as i64
            } else {
                0
            };
            numbers.standings.push(Standing {
                user,
                money,
                bet,
                bet_percent,
                tax,
                payout: 0,
            });
        }
        if season.rules == Rules::Pool {
            let bets: i64 = numbers
                .standings
                .iter()
                .fold(0i64, |acc, s| acc.saturating_add(s.bet));
            let taxes: i64 = numbers
                .standings
                .iter()
                .fold(0i64, |acc, s| acc.saturating_add(s.tax));
            numbers.carried = carried_pot;
            numbers.pot = carried_pot.saturating_add(bets).saturating_add(taxes);
        }

        if let Some(winner) = round.winner {
            let payouts: Vec<i64> = numbers
                .standings
                .iter()
                .map(|s| {
                    let mine = round.bets.iter().filter(|b| b.by == s.user);
                    mine.fold(0i64, |acc, b| acc.saturating_add(numbers.result(b, winner)))
                })
                .collect();
            for (standing, payout) in numbers.standings.iter_mut().zip(payouts) {
                standing.payout = payout;
            }
        }
        if season.rules == Rules::Pool {
            carried_pot = match round.winner {
                // Nobody on the winner, or rounding: the rest stays in the pot.
                Some(winner) => {
                    let on_winner = round.bets.iter().filter(|b| b.on == winner);
                    let paid_out = on_winner.fold(0i64, |acc, b| {
                        acc.saturating_add(numbers.result(b, winner).saturating_add(b.amount))
                    });
                    numbers.pot.saturating_sub(paid_out)
                }
                // A past round without a winner (only in voltgpt's games): the bets stay
                // with their owners, the taxes in the pot.
                None => {
                    let total_bets = numbers
                        .standings
                        .iter()
                        .fold(0i64, |acc, s| acc.saturating_add(s.bet));
                    numbers.pot.saturating_sub(total_bets)
                }
            };
        }

        // Like voltgpt, every round before the latest counts as over.
        for standing in &numbers.standings {
            carried.insert(standing.user, standing.after());
        }
        result.push(numbers);
    }
    result
}

/// One player's balance at the start of the season (`STARTING_BALANCE` for Round 1 Pool
/// joiners, `0` otherwise) and after each resolved round.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerHistory {
    pub user: u64,
    /// `balances[0]` is the starting balance before round 1 (`STARTING_BALANCE` for Round 1
    /// Pool joiners, `0` otherwise); `balances[i + 1]` is the balance after `rounds[i]`
    /// resolved.
    pub balances: Vec<i64>,
}

/// Every player's balance over the resolved rounds of a season.
#[derive(Debug, Clone, PartialEq)]
pub struct BalanceHistory {
    /// Round numbers of the resolved rounds, oldest first.
    pub rounds: Vec<i64>,
    /// One entry per player, in the order they first played.
    pub players: Vec<PlayerHistory>,
}

/// Computes each player's balance at Round 0 (`STARTING_BALANCE` for Round 1 joiners under
/// Pool rules, `0` otherwise) and after every resolved round in the season, using [`ledger`]
/// so the numbers match the wheel's standings exactly.
pub fn balance_history(season: &Season) -> BalanceHistory {
    let all_players = players(season);
    let joined = first_round(season);
    let starting = season.rules.starting_balance();
    let numbers = ledger(season);
    let mut rounds = Vec::new();
    let mut series: Vec<Vec<i64>> = all_players
        .iter()
        .map(|u| {
            let initial = if joined.get(u) == Some(&0) {
                starting
            } else {
                0
            };
            vec![initial]
        })
        .collect();

    for (round, round_ledger) in season.rounds.iter().zip(&numbers) {
        if round.winner.is_none() {
            continue;
        }
        rounds.push(round.number);
        for (user, balances) in all_players.iter().zip(&mut series) {
            let after = round_ledger.standing(*user).map_or(0, Standing::after);
            balances.push(after);
        }
    }

    let players = all_players
        .into_iter()
        .zip(series)
        .map(|(user, balances)| PlayerHistory { user, balances })
        .collect();

    BalanceHistory { rounds, players }
}

/// Whether betting for the season is complete: at least one round has resolved and at most
/// 1 option remains on the wheel (with 0 or 1 option left, there is no gamble left).
pub fn is_season_over(season: &Season) -> bool {
    if season.options.is_empty() {
        return false;
    }
    let won: Vec<u64> = season.rounds.iter().filter_map(|r| r.winner).collect();
    if won.is_empty() {
        return false;
    }
    let remaining = season.options.iter().filter(|o| !won.contains(o)).count();
    remaining <= 1
}

/// One line of a resolved round's outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub kind: OutcomeKind,
    pub user: u64,
    /// Signed: +60 for a win, -15 for a loss or tax.
    pub amount: i64,
    pub before: i64,
    pub after: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutcomeKind {
    Won,
    Lost,
    Taxed,
}

/// The outcome of a resolved round: each bet won or lost, then each tax, with the balance
/// before and after each line. Empty when the round has no winner.
pub fn outcomes(round: &Round, numbers: &RoundLedger) -> Vec<Outcome> {
    let Some(winner) = round.winner else {
        return Vec::new();
    };
    let mut balance: HashMap<u64, i64> = numbers
        .standings
        .iter()
        .map(|s| (s.user, s.money))
        .collect();
    let mut lines = Vec::new();
    let mut push = |kind, user, amount: i64| {
        let before = balance.get(&user).copied().unwrap_or(0);
        let after = before.saturating_add(amount);
        balance.insert(user, after);
        lines.push(Outcome {
            kind,
            user,
            amount,
            before,
            after,
        });
    };
    for bet in &round.bets {
        let kind = if bet.on == winner {
            OutcomeKind::Won
        } else {
            OutcomeKind::Lost
        };
        push(kind, bet.by, numbers.result(bet, winner));
    }
    for standing in numbers.standings.iter().filter(|s| s.tax > 0) {
        push(
            OutcomeKind::Taxed,
            standing.user,
            standing.tax.saturating_neg(),
        );
    }
    lines
}

/// Reads a bet amount: "50", "1,000", or "25%" of `money` rounded up.
pub fn parse_amount(input: &str, money: i64) -> Option<i64> {
    let input = input.trim();
    match input.strip_suffix('%') {
        Some(percent) => {
            let percent: i64 = percent.trim().parse().ok()?;
            if percent <= 0 || money <= 0 {
                return None;
            }
            // In i128 so a huge percentage typed in the modal can't overflow i64.
            let amount = (i128::from(money) * i128::from(percent) + 99) / 100;
            i64::try_from(amount).ok()
        }
        None => {
            let cleaned: String = input.chars().filter(|&c| c != ',' && c != '_').collect();
            cleaned.parse().ok()
        }
    }
}

/// Checks a bet in the season's latest round, which must be open. `input` is what the player
/// typed. Returns the amount, or why the bet isn't allowed (for the player).
pub fn check_bet(season: &Season, by: u64, on: u64, input: &str) -> Result<i64, String> {
    let round = match season.rounds.last() {
        Some(round) if round.winner.is_none() => round,
        _ => return Err("This round is over.".to_string()),
    };
    if is_season_over(season) {
        return Err("This season is complete — betting is closed.".to_string());
    }
    let rounds = ledger(season);
    let numbers = rounds.last().expect("one ledger entry per round");
    if numbers.options_left.len() <= 1 {
        return Err("Need at least 2 options on the wheel before betting.".to_string());
    }
    if !numbers.options_left.contains(&on) {
        return Err("That option isn't on the wheel.".to_string());
    }
    let existing = round
        .bets
        .iter()
        .find(|b| b.by == by && b.on == on)
        .map_or(0, |b| b.amount);
    // Changing a bet frees its old amount first.
    let max = numbers.usable(by).saturating_add(existing);
    // A percentage is of the round's money, so "10%" always avoids the tax.
    let amount = parse_amount(input, numbers.money(by))
        .ok_or("Type a number like 50, or a percentage like 25%.".to_string())?;

    let bets = round.bets.iter().filter(|b| b.by == by).count();
    if existing == 0 && bets >= numbers.max_bets() {
        return Err(match season.rules {
            Rules::Pool => {
                "You can only bet on 1 option per round. Remove your other bet first to switch."
                    .to_string()
            }
            Rules::Classic => format!(
                "You can only bet on half of the options ({}).",
                numbers.max_bets()
            ),
        });
    }
    if amount > max {
        return Err(match season.rules {
            Rules::Classic => format!("You don't have that much money. You can bet {max}."),
            Rules::Pool => format!(
                "You can bet at most {BET_CAP}% of your money each round. You can bet {max}."
            ),
        });
    }
    if amount <= 0 {
        return Err("You can't bet 0 or less.".to_string());
    }
    Ok(amount)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: u64 = 1;
    const BOB: u64 = 2;
    const CHARLIE: u64 = 3;
    const DANA: u64 = 4;

    fn bet(by: u64, on: u64, amount: i64) -> Bet {
        Bet { by, on, amount }
    }

    fn round(number: i64, winner: Option<u64>, claims: &[u64], bets: Vec<Bet>) -> Round {
        Round {
            id: number,
            number,
            winner,
            claims: claims.to_vec(),
            bets,
        }
    }

    fn season(options: &[u64], rounds: Vec<Round>) -> Season {
        Season {
            id: 1,
            number: 1,
            rules: Default::default(),
            options: options.to_vec(),
            movies: Default::default(),
            rounds,
        }
    }

    #[test]
    fn claims_add_up() {
        let s = season(&[], vec![round(1, None, &[ALICE], vec![])]);
        assert_eq!(ledger(&s)[0].money(ALICE), 100);
    }

    #[test]
    fn winnings_carry_over() {
        // Alice bets 50 of 100 on Bob, Bob wins with 3 options: 50 × 2 = +100.
        let s = season(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(1, Some(BOB), &[ALICE], vec![bet(ALICE, BOB, 50)]),
                round(2, None, &[ALICE], vec![]),
            ],
        );
        assert_eq!(ledger(&s)[1].money(ALICE), 300);
    }

    #[test]
    fn tax_for_betting_too_little() {
        // No bet: 0% → 30% tax of 100.
        let s = season(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(1, Some(BOB), &[ALICE], vec![]),
                round(2, None, &[ALICE], vec![]),
            ],
        );
        let rounds = ledger(&s);
        assert_eq!(rounds[0].standing(ALICE).unwrap().tax, 30);
        assert_eq!(rounds[1].money(ALICE), 170);
    }

    #[test]
    fn no_tax_from_ten_percent() {
        for amount in [10, 20] {
            let s = season(
                &[ALICE, BOB],
                vec![round(1, None, &[ALICE], vec![bet(ALICE, BOB, amount)])],
            );
            assert_eq!(ledger(&s)[0].standing(ALICE).unwrap().tax, 0);
        }
    }

    #[test]
    fn safe_bet_rounds_up() {
        let standing = |money| Standing {
            user: ALICE,
            money,
            bet: 0,
            bet_percent: 0,
            tax: 0,
            payout: 0,
        };
        for (money, safe) in [(100, 10), (340, 34), (101, 11), (0, 0)] {
            assert_eq!(standing(money).safe_bet(), safe, "{money}");
        }
    }

    #[test]
    fn usable_money_leaves_out_open_bets() {
        let s = season(
            &[ALICE, BOB, CHARLIE],
            vec![round(1, None, &[ALICE], vec![bet(ALICE, BOB, 30)])],
        );
        assert_eq!(ledger(&s)[0].usable(ALICE), 70);
        assert_eq!(ledger(&s)[0].usable(BOB), 0);
    }

    #[test]
    fn pool_bets_are_capped_at_half_the_money_and_one_option() {
        // Alice claims in round 1: 500 starting balance + 100 claim = 600, so 50% cap is 300.
        let mut s = season(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![round(1, None, &[ALICE], vec![bet(ALICE, BOB, 100)])],
        );
        s.rules = Rules::Pool;
        assert_eq!(ledger(&s)[0].money(ALICE), 600);
        assert_eq!(ledger(&s)[0].usable(ALICE), 200);
        assert_eq!(ledger(&s)[0].max_bets(), 1);
        // Pool rules allow only 1 option per round, so a second option is refused.
        let second_err = check_bet(&s, ALICE, CHARLIE, "60").unwrap_err();
        assert!(second_err.contains("1 option"), "{second_err}");
        // Changing the existing bet on Bob frees its old amount first.
        assert_eq!(check_bet(&s, ALICE, BOB, "300"), Ok(300));
        assert!(check_bet(&s, ALICE, BOB, "301").is_err());
        assert_eq!(check_bet(&s, ALICE, BOB, "50%"), Ok(300));
        assert!(check_bet(&s, ALICE, BOB, "51%").is_err());

        // Without an existing bet, Alice can pick any option up to 50%.
        let empty = pool(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![round(1, None, &[ALICE], vec![])],
        );
        assert_eq!(check_bet(&empty, ALICE, CHARLIE, "10%"), Ok(60));
        assert_eq!(check_bet(&empty, ALICE, CHARLIE, "50%"), Ok(300));
        assert!(check_bet(&empty, ALICE, CHARLIE, "51%").is_err());
    }

    #[test]
    fn pool_cap_allows_fifty_percent_of_odd_money() {
        // Alice starts with 600, bets 61 (>= 10%, so no tax) and loses, starting round 2
        // with 539: 50% is 269.5, rounded up to 270.
        let mut s = season(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(1, Some(CHARLIE), &[ALICE], vec![bet(ALICE, BOB, 61)]),
                round(2, None, &[], vec![]),
            ],
        );
        s.rules = Rules::Pool;
        assert_eq!(ledger(&s)[1].money(ALICE), 539);
        assert_eq!(ledger(&s)[1].usable(ALICE), 270);
        assert_eq!(check_bet(&s, ALICE, BOB, "50%"), Ok(270));
        assert!(check_bet(&s, ALICE, BOB, "271").is_err());
    }

    #[test]
    fn winners_leave_the_wheel() {
        let s = season(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(1, Some(BOB), &[], vec![]),
                round(2, None, &[], vec![]),
            ],
        );
        let rounds = ledger(&s);
        assert_eq!(rounds[0].options_left, [ALICE, BOB, CHARLIE]);
        assert_eq!(rounds[1].options_left, [ALICE, CHARLIE]);
        assert_eq!(rounds[0].max_bets(), 2);
        assert_eq!(rounds[1].max_bets(), 1);
    }

    /// voltgpt's TestStatusEmbedSortsPlayersByBankrollAndBoldsThreshold.
    #[test]
    fn same_balances_as_voltgpt() {
        let s = season(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, BOB, CHARLIE],
                    vec![bet(ALICE, BOB, 20)],
                ),
                round(2, None, &[ALICE], vec![bet(ALICE, BOB, 30)]),
            ],
        );
        let current = &ledger(&s)[1];
        assert_eq!(current.money(ALICE), 240);
        assert_eq!(current.money(BOB), 70);
        assert_eq!(current.money(CHARLIE), 70);
        assert_eq!(current.standing(ALICE).unwrap().bet_percent, 12);
        assert!(current.standing(BOB).unwrap().under_threshold());
    }

    /// voltgpt's TestResolvedOutcomeColumnsOrderByAmount and the delta column.
    #[test]
    fn outcome_lines() {
        let r = round(
            1,
            Some(BOB),
            &[ALICE, BOB, CHARLIE, DANA],
            vec![bet(ALICE, BOB, 20), bet(DANA, BOB, 10), bet(BOB, ALICE, 15)],
        );
        let s = season(&[ALICE, BOB, CHARLIE, DANA], vec![r.clone()]);
        let numbers = &ledger(&s)[0];
        let lines = outcomes(&r, numbers);
        let summary: Vec<(OutcomeKind, u64, i64, i64, i64)> = lines
            .iter()
            .map(|o| (o.kind, o.user, o.amount, o.before, o.after))
            .collect();
        assert_eq!(
            summary,
            [
                (OutcomeKind::Won, ALICE, 60, 100, 160),
                (OutcomeKind::Won, DANA, 30, 100, 130),
                (OutcomeKind::Lost, BOB, -15, 100, 85),
                (OutcomeKind::Taxed, CHARLIE, -30, 100, 70),
            ]
        );
        assert!(outcomes(&round(2, None, &[], vec![]), numbers).is_empty());
    }

    fn pool(options: &[u64], rounds: Vec<Round>) -> Season {
        Season {
            rules: Rules::Pool,
            ..season(options, rounds)
        }
    }

    #[test]
    fn pool_split_by_stake() {
        // Everyone starts at 500 + 100 claim = 600.
        // Bets 120 + 60 + 90 = 270 and Charlie's tax 180 make a pot of 450.
        // Alice (120) and Dana (60) bet on Bob, so they get 300 (+180) and 150 (+90) back.
        let r = round(
            1,
            Some(BOB),
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                bet(ALICE, BOB, 120),
                bet(DANA, BOB, 60),
                bet(BOB, ALICE, 90),
            ],
        );
        let s = pool(&[ALICE, BOB, CHARLIE, DANA], vec![r.clone()]);
        let numbers = &ledger(&s)[0];
        assert_eq!(numbers.pot, 450);
        assert_eq!(numbers.odds(BOB), Some(2.5));
        assert_eq!(numbers.odds(CHARLIE), None);
        let after: Vec<i64> = [ALICE, BOB, CHARLIE, DANA]
            .iter()
            .map(|&u| numbers.standing(u).unwrap().after())
            .collect();
        assert_eq!(after, [780, 510, 420, 690]);
        let won: Vec<(u64, i64)> = outcomes(&r, numbers)
            .iter()
            .filter(|o| o.kind == OutcomeKind::Won)
            .map(|o| (o.user, o.amount))
            .collect();
        assert_eq!(won, [(ALICE, 180), (DANA, 90)]);
    }

    #[test]
    fn pool_nobody_won_carries_over() {
        // Nobody bet on Charlie, so round 2 starts with round 1's pot of 450.
        let s = pool(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(
                    1,
                    Some(CHARLIE),
                    &[ALICE, BOB, CHARLIE, DANA],
                    vec![
                        bet(ALICE, BOB, 120),
                        bet(DANA, BOB, 60),
                        bet(BOB, ALICE, 90),
                    ],
                ),
                round(2, Some(BOB), &[ALICE], vec![bet(ALICE, BOB, 58)]),
            ],
        );
        let rounds = ledger(&s);
        assert_eq!(rounds[1].carried, 450);
        assert_eq!(rounds[1].money(ALICE), 580);
        // 450 carried, Alice's 58, and the others' taxes: 153 + 126 + 162.
        assert_eq!(rounds[1].pot, 949);
        assert_eq!(rounds[1].standing(ALICE).unwrap().payout, 891);
        // Money only moves between players and the pot.
        let total = |n: &RoundLedger| n.standings.iter().map(|s| s.after()).sum::<i64>();
        assert_eq!(total(&rounds[0]) + 450, 4 * (STARTING_BALANCE + CLAIM));
        assert_eq!(total(&rounds[1]), 4 * (STARTING_BALANCE + CLAIM) + CLAIM);
    }

    #[test]
    fn pool_rounding_stays_in_the_pot() {
        // A pot of 241 shared 60 : 120 is 80.33 and 160.67, so 1 is left for round 2.
        let s = pool(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, BOB, CHARLIE],
                    vec![
                        bet(ALICE, BOB, 60),
                        bet(BOB, BOB, 120),
                        bet(CHARLIE, ALICE, 61),
                    ],
                ),
                round(2, None, &[], vec![]),
            ],
        );
        let rounds = ledger(&s);
        assert_eq!(rounds[0].standing(ALICE).unwrap().payout, 20);
        assert_eq!(rounds[0].standing(BOB).unwrap().payout, 40);
        assert_eq!(rounds[1].carried, 1);
    }

    #[test]
    fn pool_late_joiner_gets_starting_balance_without_altering_earlier_rounds() {
        let base = pool(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, BOB],
                    vec![bet(ALICE, BOB, 100), bet(BOB, ALICE, 100)],
                ),
                round(2, None, &[ALICE], vec![]),
            ],
        );
        let before_join = ledger(&base);

        // Charlie joins for the first time in round 2.
        let mut with_late = base.clone();
        with_late.rounds[1].claims.push(CHARLIE);
        let after_join = ledger(&with_late);

        // Round 1 pot, taxes, and Alice/Bob outcomes are completely unchanged.
        assert_eq!(after_join[0].pot, before_join[0].pot);
        assert_eq!(
            after_join[0].standing(ALICE),
            before_join[0].standing(ALICE)
        );
        assert_eq!(after_join[0].standing(BOB), before_join[0].standing(BOB));
        let charlie_r1 = after_join[0].standing(CHARLIE).unwrap();
        assert_eq!(
            (charlie_r1.money, charlie_r1.tax, charlie_r1.after()),
            (0, 0, 0)
        );

        // In round 2, Charlie receives STARTING_BALANCE + CLAIM = 600.
        assert_eq!(after_join[1].money(CHARLIE), STARTING_BALANCE + CLAIM);

        // In round 3, Charlie does NOT receive STARTING_BALANCE a second time.
        let mut r3 = with_late.clone();
        r3.rounds[1].winner = Some(CHARLIE);
        r3.rounds.push(round(3, None, &[CHARLIE], vec![]));
        let rounds3 = ledger(&r3);
        let charlie_r2_after = rounds3[1].standing(CHARLIE).unwrap().after();
        assert_eq!(rounds3[2].money(CHARLIE), charlie_r2_after + CLAIM);
    }

    #[test]
    fn rules_names() {
        for rules in [Rules::Classic, Rules::Pool] {
            assert_eq!(Rules::parse(rules.as_str()), Some(rules));
        }
    }

    #[test]
    fn amounts() {
        assert_eq!(parse_amount("50", 200), Some(50));
        assert_eq!(parse_amount(" 25% ", 201), Some(51));
        assert_eq!(parse_amount("100%", 70), Some(70));
        assert_eq!(parse_amount("lots", 70), None);
        // Huge percentages don't overflow i64.
        assert_eq!(parse_amount("9223372036854775807%", 200), None);
        assert_eq!(
            parse_amount("1000000000000000000%", 100),
            Some(1_000_000_000_000_000_000)
        );
        assert_eq!(parse_amount("1000000000000000000%", 1000), None);
    }

    #[test]
    fn negative_balance_never_produces_negative_tax_or_drains_pot() {
        // Admin bet gave Alice a 700 bet in round 1 with 600 (500 start + 100 claim), so
        // she loses 700 and carries -100 into round 2. She must not get a negative tax that
        // adds money or drains the Pool pot.
        let s = pool(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, CHARLIE],
                    vec![bet(ALICE, CHARLIE, 700), bet(CHARLIE, BOB, 100)],
                ),
                round(2, None, &[CHARLIE], vec![]),
            ],
        );
        let rounds = ledger(&s);
        let alice = rounds[1].standing(ALICE).unwrap();
        assert_eq!(alice.money, -100);
        assert_eq!(alice.tax, 0);
        assert_eq!(alice.safe_bet(), 0);
        assert_eq!(alice.after(), -100);
        // Round 2 pot has only Charlie's positive tax (not reduced by Alice's negative balance).
        let charlie = rounds[1].standing(CHARLIE).unwrap();
        assert!(charlie.tax > 0);
        assert_eq!(rounds[1].pot, rounds[1].carried + charlie.tax);
    }

    #[test]
    fn bet_checks() {
        // 4 options: at most 2 bets each. Alice has 100.
        let open = |bets| {
            season(
                &[ALICE, BOB, CHARLIE, DANA],
                vec![round(1, None, &[ALICE], bets)],
            )
        };
        assert_eq!(check_bet(&open(vec![]), ALICE, BOB, "25%"), Ok(25));
        assert_eq!(check_bet(&open(vec![]), ALICE, BOB, "100"), Ok(100));
        assert!(check_bet(&open(vec![]), ALICE, BOB, "101").is_err());
        assert!(check_bet(&open(vec![]), ALICE, BOB, "0").is_err());
        assert!(check_bet(&open(vec![]), ALICE, BOB, "-5").is_err());
        assert!(check_bet(&open(vec![]), ALICE, BOB, "abc").is_err());
        assert!(check_bet(&open(vec![]), ALICE, 99, "10").is_err());
        // Someone who never claimed has nothing to bet.
        assert!(check_bet(&open(vec![]), BOB, ALICE, "1").is_err());

        // Changing a bet can use its old amount.
        let one = open(vec![bet(ALICE, BOB, 60)]);
        assert_eq!(check_bet(&one, ALICE, BOB, "100"), Ok(100));
        assert!(check_bet(&one, ALICE, CHARLIE, "41").is_err());
        assert_eq!(check_bet(&one, ALICE, CHARLIE, "40%"), Ok(40));
        assert!(check_bet(&one, ALICE, CHARLIE, "41%").is_err());

        // A third option is too many, but changing one of the two is fine.
        let two = open(vec![bet(ALICE, BOB, 10), bet(ALICE, CHARLIE, 10)]);
        assert!(check_bet(&two, ALICE, DANA, "10").is_err());
        assert_eq!(check_bet(&two, ALICE, BOB, "20"), Ok(20));

        // Winners leave the wheel, and a resolved round takes no bets.
        let later = season(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(1, Some(BOB), &[ALICE], vec![bet(ALICE, CHARLIE, 10)]),
                round(2, None, &[], vec![]),
            ],
        );
        assert!(check_bet(&later, ALICE, BOB, "10").is_err());
        assert_eq!(check_bet(&later, ALICE, CHARLIE, "10"), Ok(10));
        let mut resolved = later.clone();
        resolved.rounds.pop();
        assert!(check_bet(&resolved, ALICE, CHARLIE, "10").is_err());
    }

    #[test]
    fn balance_history_starts_at_starting_balance_and_matches_ledger() {
        // Round 1 (Pool): Alice, Bob, Charlie claim 100 (+ 500 starting = 600 each).
        // Alice bets 120 on Bob, Bob bets 90 on Alice, Charlie doesn't bet (tax 180).
        // Pot = 120 + 90 + 180 = 390. Bob wins: Alice gets whole pot 390 (payout +270 -> 870).
        // Bob loses 90 (-> 510). Charlie loses 180 tax (-> 420).
        // Round 2 (Pool): Alice and Bob claim 100 (Alice 970, Bob 610, Charlie 420); Dana joins
        // late (500 + 100 = 600) and bets 60 on Alice.
        // Alice bets 100 on Charlie, Bob bets 100 on Alice, Charlie bets 50 on Charlie.
        // Pot = 100 + 100 + 50 + 60 = 310. Charlie wins: Alice (100/150 of 310 = 206, +106 -> 1076),
        // Charlie (50/150 of 310 = 103, +53 -> 473), Bob (-100 -> 510), Dana (-60 -> 540).
        // Round 3 is open and must not appear in history yet.
        let s = pool(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, BOB, CHARLIE],
                    vec![bet(ALICE, BOB, 120), bet(BOB, ALICE, 90)],
                ),
                round(
                    2,
                    Some(CHARLIE),
                    &[ALICE, BOB, DANA],
                    vec![
                        bet(ALICE, CHARLIE, 100),
                        bet(BOB, ALICE, 100),
                        bet(CHARLIE, CHARLIE, 50),
                        bet(DANA, ALICE, 60),
                    ],
                ),
                round(3, None, &[ALICE], vec![]),
            ],
        );

        let history = balance_history(&s);
        assert_eq!(history.rounds, [1, 2]);
        assert_eq!(
            history.players,
            [
                PlayerHistory {
                    user: ALICE,
                    balances: vec![STARTING_BALANCE, 870, 1076],
                },
                PlayerHistory {
                    user: BOB,
                    balances: vec![STARTING_BALANCE, 510, 510],
                },
                PlayerHistory {
                    user: CHARLIE,
                    balances: vec![STARTING_BALANCE, 420, 473],
                },
                PlayerHistory {
                    user: DANA,
                    balances: vec![0, 0, 540],
                },
            ]
        );
        // Verify exact agreement with ledger standings after each resolved round.
        let rounds = ledger(&s);
        for player in &history.players {
            assert_eq!(
                player.balances[1],
                rounds[0].standing(player.user).unwrap().after()
            );
            assert_eq!(
                player.balances[2],
                rounds[1].standing(player.user).unwrap().after()
            );
        }

        // Classic seasons still start at 0.
        let classic = season(
            &[ALICE, BOB, CHARLIE],
            vec![round(1, Some(BOB), &[ALICE], vec![bet(ALICE, BOB, 20)])],
        );
        assert_eq!(balance_history(&classic).players[0].balances, vec![0, 140]);
    }

    #[test]
    fn balance_history_with_no_resolved_rounds() {
        let s = pool(
            &[ALICE, BOB],
            vec![round(1, None, &[ALICE], vec![bet(ALICE, BOB, 60)])],
        );
        let history = balance_history(&s);
        assert!(history.rounds.is_empty());
        assert_eq!(
            history.players,
            [PlayerHistory {
                user: ALICE,
                balances: vec![STARTING_BALANCE],
            }]
        );
    }

    #[test]
    fn season_end_detection_and_one_option_finale() {
        // Empty wheel is never "over".
        let empty = pool(&[], vec![round(1, None, &[], vec![])]);
        assert!(!is_season_over(&empty));

        // Fresh season with 1 option added so far (no resolved rounds yet) is NOT over.
        let setup_one = pool(&[ALICE], vec![round(1, None, &[ALICE], vec![])]);
        assert!(!is_season_over(&setup_one));
        // But betting and tax are disabled until at least 2 options are on the wheel.
        assert_eq!(ledger(&setup_one)[0].max_bets(), 0);
        assert_eq!(ledger(&setup_one)[0].standing(ALICE).unwrap().tax, 0);
        assert!(check_bet(&setup_one, ALICE, ALICE, "60").is_err());

        // 3 options, 1 resolved -> 2 options left -> still running.
        let mid = pool(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(1, Some(ALICE), &[ALICE], vec![]),
                round(2, None, &[], vec![]),
            ],
        );
        assert!(!is_season_over(&mid));
        assert_eq!(ledger(&mid)[1].max_bets(), 1);

        // 2 options, 1 resolved -> only 1 option remains -> season is over!
        let one_left_no_r2 = pool(
            &[ALICE, BOB],
            vec![round(1, Some(ALICE), &[ALICE, BOB], vec![])],
        );
        assert!(is_season_over(&one_left_no_r2));
        // Final resolved round without a trailing open round is still undoable.
        assert!(can_undo(&one_left_no_r2, 0));
        assert_eq!(undoable_round(&one_left_no_r2), Some(0));

        // Even with a trailing empty round (e.g. legacy state), 1 option left is over,
        // carries zero tax, and rejects bets.
        let one_left_with_r2 = pool(
            &[ALICE, BOB],
            vec![
                round(1, Some(ALICE), &[ALICE, BOB], vec![]),
                round(2, None, &[], vec![]),
            ],
        );
        assert!(is_season_over(&one_left_with_r2));
        assert_eq!(ledger(&one_left_with_r2)[1].max_bets(), 0);
        assert_eq!(ledger(&one_left_with_r2)[1].standing(ALICE).unwrap().tax, 0);
        assert!(check_bet(&one_left_with_r2, ALICE, BOB, "60").is_err());

        // Classic seasons also end cleanly when 1 option remains.
        let classic_done = season(
            &[ALICE, BOB],
            vec![round(1, Some(ALICE), &[ALICE, BOB], vec![])],
        );
        assert!(is_season_over(&classic_done));

        // Both options won -> season is over.
        let done = pool(
            &[ALICE, BOB],
            vec![
                round(1, Some(ALICE), &[ALICE], vec![]),
                round(2, Some(BOB), &[BOB], vec![]),
                round(3, None, &[], vec![]),
            ],
        );
        assert!(is_season_over(&done));
        assert_eq!(undoable_round(&done), Some(1));
        assert!(!can_undo(&done, 0));
    }

    #[test]
    fn sealed_bets_only_for_open_pool_rounds() {
        let open = round(1, None, &[ALICE], vec![bet(ALICE, BOB, 60)]);
        let resolved = round(1, Some(BOB), &[ALICE], vec![bet(ALICE, BOB, 60)]);
        assert!(is_sealed(Rules::Pool, &open));
        assert!(!is_sealed(Rules::Pool, &resolved));
        assert!(!is_sealed(Rules::Classic, &open));
        assert!(!is_sealed(Rules::Classic, &resolved));
    }

    #[test]
    fn huge_balances_and_classic_payouts_never_overflow() {
        // Huge money in standing: safe_bet and Pool usable cap must not overflow i64.
        let huge = i64::MAX / 2;
        let standing = Standing {
            user: ALICE,
            money: huge,
            bet: 0,
            bet_percent: 0,
            tax: 0,
            payout: 0,
        };
        assert!(standing.safe_bet() > 0);

        let rl = RoundLedger {
            number: 1,
            rules: Rules::Pool,
            options_left: vec![ALICE, BOB, CHARLIE, DANA],
            standings: vec![standing],
            totals: HashMap::new(),
            carried: 0,
            pot: 0,
        };
        assert!(rl.usable(ALICE) > 0);

        // Classic payout saturates cleanly instead of panicking on overflow.
        let classic_rl = RoundLedger {
            rules: Rules::Classic,
            ..rl
        };
        assert_eq!(classic_rl.result(&bet(ALICE, BOB, i64::MAX), BOB), i64::MAX);

        // Ledger with extreme admin-inserted bet + repeated classic wins stays saturating.
        let extreme = season(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(1, Some(BOB), &[ALICE], vec![bet(ALICE, BOB, i64::MAX / 2)]),
                round(2, None, &[ALICE], vec![]),
            ],
        );
        let rounds = ledger(&extreme);
        assert_eq!(rounds[0].standing(ALICE).unwrap().payout, i64::MAX);
        assert_eq!(rounds[1].money(ALICE), i64::MAX);
        assert!(rounds[1].standing(ALICE).unwrap().tax > 0);
    }
}
