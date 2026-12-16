//! The money: who has how much in each round. Pure functions over plain values, no
//! Discord or database, so every rule is tested here.
//!
//! The rules:
//!
//! - Every round a player can claim 100.
//! - When a round is over, a player who bet less than 10% of their money loses 3% of it per
//!   missing percentage point (up to 30%).
//! - A player can bet on at most half of the options left, rounded up.
//! - Under pool rules a player's bets in one round add up to at most half of their money,
//!   rounded up.
//! - Payouts depend on the season's [`Rules`]. Classic (voltgpt's): a winning bet pays
//!   `amount × (options − 1)`, where options are the wheel options left in that round.
//!   Pool: every bet and tax of the round goes into a pot, which the bets on the winner
//!   share by stake. Either way a losing bet loses its amount.
//! - Integer division truncates, as in Go.
//!
//! Balances are never stored. [`ledger`] folds over the rounds once and returns everything
//! the status picture, the bet checks and the chat tool need.

use std::collections::HashMap;

/// What a player gets for claiming.
pub const CLAIM: i64 = 100;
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
        (self.rules == Rules::Pool && total > 0).then(|| self.pot as f64 / total as f64)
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

    /// How many options one player may bet on: half of those left, rounded up.
    pub fn max_bets(&self) -> usize {
        self.options_left.len().div_ceil(2)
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

/// Whether the winner of round `index` can be undone: it's the round before the latest one,
/// and nobody has bet in the latest round yet.
pub fn can_undo(season: &Season, index: usize) -> bool {
    let rounds = &season.rounds;
    index + 2 == rounds.len() && rounds[index].winner.is_some() && rounds[index + 1].bets.is_empty()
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
        let mut numbers = RoundLedger {
            number: round.number,
            rules: season.rules,
            options_left: options_left(season, index),
            standings: Vec::new(),
            totals,
            carried: 0,
            pot: 0,
        };

        // Money, bets and tax first: under pool rules the payouts depend on everyone's tax.
        for &user in &players {
            let claims = round.claims.iter().filter(|&&c| c == user).count() as i64;
            let money = carried
                .get(&user)
                .copied()
                .unwrap_or(0)
                .saturating_add(CLAIM.saturating_mul(claims));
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
            let tax = if money > 0 && bet_percent < TAX_THRESHOLD {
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

/// One player's balance at the start of the season (0) and after each resolved round.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerHistory {
    pub user: u64,
    /// `balances[0]` is 0 (before round 1); `balances[i + 1]` is the balance after
    /// `rounds[i]` resolved.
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

/// Computes each player's balance at Round 0 (0) and after every resolved round in the
/// season, using [`ledger`] so the numbers match the wheel's standings exactly.
pub fn balance_history(season: &Season) -> BalanceHistory {
    let all_players = players(season);
    let numbers = ledger(season);
    let mut rounds = Vec::new();
    let mut series: Vec<Vec<i64>> = all_players.iter().map(|_| vec![0]).collect();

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

/// Whether every option on the wheel has won (at least one option exists and none remain).
pub fn is_season_over(season: &Season) -> bool {
    if season.options.is_empty() {
        return false;
    }
    let won: Vec<u64> = season.rounds.iter().filter_map(|r| r.winner).collect();
    season.options.iter().all(|option| won.contains(option))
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
    let rounds = ledger(season);
    let numbers = rounds.last().expect("one ledger entry per round");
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
        return Err(format!(
            "You can only bet on half of the options ({}).",
            numbers.max_bets()
        ));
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
    fn pool_bets_are_capped_at_half_the_money() {
        let mut s = season(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![round(1, None, &[ALICE], vec![bet(ALICE, BOB, 30)])],
        );
        s.rules = Rules::Pool;
        assert_eq!(ledger(&s)[0].usable(ALICE), 20);
        assert_eq!(check_bet(&s, ALICE, CHARLIE, "20"), Ok(20));
        assert!(check_bet(&s, ALICE, CHARLIE, "21").is_err());
        // Changing a bet frees its old amount first.
        assert_eq!(check_bet(&s, ALICE, BOB, "50"), Ok(50));
        assert!(check_bet(&s, ALICE, BOB, "51").is_err());
        assert_eq!(check_bet(&s, ALICE, CHARLIE, "10%"), Ok(10));
        assert!(check_bet(&s, ALICE, CHARLIE, "21%").is_err());
    }

    #[test]
    fn pool_cap_allows_fifty_percent_of_odd_money() {
        // Alice loses 11 of 100, so she starts round 2 with 89: 50% is 44.5, rounded up.
        let mut s = season(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(1, Some(CHARLIE), &[ALICE], vec![bet(ALICE, BOB, 11)]),
                round(2, None, &[], vec![]),
            ],
        );
        s.rules = Rules::Pool;
        assert_eq!(ledger(&s)[1].money(ALICE), 89);
        assert_eq!(ledger(&s)[1].usable(ALICE), 45);
        assert_eq!(check_bet(&s, ALICE, BOB, "50%"), Ok(45));
        assert!(check_bet(&s, ALICE, BOB, "46").is_err());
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
        // Bets 45 and Charlie's tax 30 make a pot of 75. Alice and Dana bet 20 and 10 on
        // Bob, so they get 50 and 25 of it back.
        let r = round(
            1,
            Some(BOB),
            &[ALICE, BOB, CHARLIE, DANA],
            vec![bet(ALICE, BOB, 20), bet(DANA, BOB, 10), bet(BOB, ALICE, 15)],
        );
        let s = pool(&[ALICE, BOB, CHARLIE, DANA], vec![r.clone()]);
        let numbers = &ledger(&s)[0];
        assert_eq!(numbers.pot, 75);
        assert_eq!(numbers.odds(BOB), Some(2.5));
        assert_eq!(numbers.odds(CHARLIE), None);
        let after: Vec<i64> = [ALICE, BOB, CHARLIE, DANA]
            .iter()
            .map(|&u| numbers.standing(u).unwrap().after())
            .collect();
        assert_eq!(after, [130, 85, 70, 115]);
        let won: Vec<(u64, i64)> = outcomes(&r, numbers)
            .iter()
            .filter(|o| o.kind == OutcomeKind::Won)
            .map(|o| (o.user, o.amount))
            .collect();
        assert_eq!(won, [(ALICE, 30), (DANA, 15)]);
    }

    #[test]
    fn pool_nobody_won_carries_over() {
        // Nobody bet on Charlie, so round 2 starts with round 1's pot of 75.
        let s = pool(
            &[ALICE, BOB, CHARLIE, DANA],
            vec![
                round(
                    1,
                    Some(CHARLIE),
                    &[ALICE, BOB, CHARLIE, DANA],
                    vec![bet(ALICE, BOB, 20), bet(DANA, BOB, 10), bet(BOB, ALICE, 15)],
                ),
                round(2, Some(BOB), &[ALICE], vec![bet(ALICE, BOB, 18)]),
            ],
        );
        let rounds = ledger(&s);
        assert_eq!(rounds[1].carried, 75);
        assert_eq!(rounds[1].money(ALICE), 180);
        // 75 carried, Alice's 18, and the others' taxes: 25 + 27 + 21.
        assert_eq!(rounds[1].pot, 166);
        assert_eq!(rounds[1].standing(ALICE).unwrap().payout, 148);
        // Money only moves between players and the pot.
        let total = |n: &RoundLedger| n.standings.iter().map(|s| s.after()).sum::<i64>();
        assert_eq!(total(&rounds[0]) + 75, 400);
        assert_eq!(total(&rounds[1]), 400 + 100);
    }

    #[test]
    fn pool_rounding_stays_in_the_pot() {
        // A pot of 61 shared 10 : 20 is 20.33 and 40.67, so 1 is left for round 2.
        let s = pool(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, BOB, CHARLIE],
                    vec![
                        bet(ALICE, BOB, 10),
                        bet(BOB, BOB, 20),
                        bet(CHARLIE, ALICE, 31),
                    ],
                ),
                round(2, None, &[], vec![]),
            ],
        );
        let rounds = ledger(&s);
        assert_eq!(rounds[0].standing(ALICE).unwrap().payout, 10);
        assert_eq!(rounds[0].standing(BOB).unwrap().payout, 20);
        assert_eq!(rounds[1].carried, 1);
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
        // Admin /wheel bet gave Alice a 200 bet in round 1 with only 100, so she loses 200
        // and carries -100 into round 2. She must not get a negative tax that adds money or
        // drains the Pool pot.
        let s = pool(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, CHARLIE],
                    vec![bet(ALICE, CHARLIE, 200), bet(CHARLIE, BOB, 50)],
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
    fn balance_history_starts_at_zero_and_matches_ledger() {
        // Round 1 (Pool): Alice, Bob, Charlie claim 100.
        // Alice bets 20 on Bob, Bob bets 15 on Alice, Charlie doesn't bet (tax 30).
        // Pot = 20 + 15 + 30 = 65. Bob wins: Alice gets whole pot 65 (payout +45 -> 145).
        // Bob loses 15 (-> 85). Charlie loses 30 tax (-> 70).
        // Round 2 (Pool): Alice and Bob claim 100 (Alice 245, Bob 185, Charlie 70).
        // Alice bets 25 on Charlie, Bob bets 25 on Alice, Charlie bets 10 on Charlie.
        // Pot = 25 + 25 + 10 = 60. Charlie wins: Alice (25/35 of 60 = 42, payout +17 -> 262),
        // Charlie (10/35 of 60 = 17, payout +7 -> 77), Bob (-25 -> 160).
        // Round 3 is open and must not appear in history yet.
        let s = pool(
            &[ALICE, BOB, CHARLIE],
            vec![
                round(
                    1,
                    Some(BOB),
                    &[ALICE, BOB, CHARLIE],
                    vec![bet(ALICE, BOB, 20), bet(BOB, ALICE, 15)],
                ),
                round(
                    2,
                    Some(CHARLIE),
                    &[ALICE, BOB],
                    vec![
                        bet(ALICE, CHARLIE, 25),
                        bet(BOB, ALICE, 25),
                        bet(CHARLIE, CHARLIE, 10),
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
                    balances: vec![0, 145, 262],
                },
                PlayerHistory {
                    user: BOB,
                    balances: vec![0, 85, 160],
                },
                PlayerHistory {
                    user: CHARLIE,
                    balances: vec![0, 70, 77],
                },
            ]
        );
        // Verify exact agreement with ledger standings after each resolved round.
        let rounds = ledger(&s);
        for player in &history.players {
            assert_eq!(player.balances[0], 0);
            assert_eq!(
                player.balances[1],
                rounds[0].standing(player.user).unwrap().after()
            );
            assert_eq!(
                player.balances[2],
                rounds[1].standing(player.user).unwrap().after()
            );
        }
    }

    #[test]
    fn balance_history_with_no_resolved_rounds() {
        let s = pool(
            &[ALICE, BOB],
            vec![round(1, None, &[ALICE], vec![bet(ALICE, BOB, 20)])],
        );
        let history = balance_history(&s);
        assert!(history.rounds.is_empty());
        assert_eq!(
            history.players,
            [PlayerHistory {
                user: ALICE,
                balances: vec![0],
            }]
        );
    }

    #[test]
    fn season_end_detection() {
        // Empty wheel is never "over".
        let empty = pool(&[], vec![round(1, None, &[], vec![])]);
        assert!(!is_season_over(&empty));

        // 2 options, 1 resolved -> still 1 option left.
        let mid = pool(
            &[ALICE, BOB],
            vec![
                round(1, Some(ALICE), &[ALICE], vec![]),
                round(2, None, &[], vec![]),
            ],
        );
        assert!(!is_season_over(&mid));

        // Both options won -> season is over (even with the new empty round appended).
        let done = pool(
            &[ALICE, BOB],
            vec![
                round(1, Some(ALICE), &[ALICE], vec![]),
                round(2, Some(BOB), &[BOB], vec![]),
                round(3, None, &[], vec![]),
            ],
        );
        assert!(is_season_over(&done));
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
