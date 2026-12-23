//! `get_wheel_status`: the wheel game for chat, read only.

use serde_json::{Value, json};

use super::actions::Game;
use super::ledger::{self, OutcomeKind, Rules, Season, outcomes};
use super::ui::{Names, help_text, name, with_movie};
use super::{names, store};
use crate::ai::ToolDef;
use crate::core::{Asker, BotCtx, Result, user_error};
use crate::util::count;

pub fn defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "get_wheel_status",
        description: "The movie wheel betting game of this server: any season's or round's state, the options left on the wheel with the movies they picked, past winners, every player's money, the claims and bets, and how a resolved round paid out. Read only.",
        parameters: json!({
            "type": "object",
            "properties": {
                "season": {"type": "integer", "description": "Optional season number (1-based). Default: the current active season."},
                "round": {"type": "integer", "description": "Which round. Default: the latest round of that season."}
            },
        }),
    }]
}

pub async fn run(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let Some(guild) = asker.guild else {
        return Err(user_error("The wheel only exists in servers."));
    };
    let requested_season = args.get("season").and_then(Value::as_i64);
    let (game, total_seasons): (Option<Game>, usize) = ctx
        .db
        .read(move |conn| {
            let list = store::seasons(conn, guild.get())?;
            let total = list.len();
            if total == 0 {
                return Ok((None, 0));
            }
            let (id, active) = match requested_season {
                Some(number) => {
                    let found = usize::try_from(number.saturating_sub(1))
                        .ok()
                        .filter(|_| number >= 1)
                        .and_then(|n| list.get(n))
                        .ok_or_else(|| {
                            user_error(format!(
                                "This server has {} {} (pick 1 to {total}).",
                                total,
                                if total == 1 { "season" } else { "seasons" }
                            ))
                        })?;
                    (found.id, found.ended_at.is_none())
                }
                None => match store::active_season(conn, guild.get())? {
                    Some(id) => (id, true),
                    None => {
                        let last = list.last().expect("non-empty seasons list");
                        (last.id, false)
                    }
                },
            };
            Ok((
                Some(Game {
                    season: store::load_season(conn, id)?,
                    active,
                }),
                total,
            ))
        })
        .await?;
    let Some(game) = game else {
        return Ok("No movie wheel game is running in this server.".to_string());
    };

    let count = game.season.rounds.len();
    let index = match args["round"].as_i64() {
        None => count - 1,
        // The model picks the number, so it can be anything: checked_sub instead of - 1.
        Some(number) => number
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n < count)
            .ok_or_else(|| user_error(format!("The rounds are 1 to {count}.")))?,
    };
    let names = names::lookup(ctx, guild, &ledger::users(&game.season)).await;
    let mut text = describe(&game.season, index, &names, asker.user.get());
    if total_seasons > 1 {
        let status = if game.active { "active" } else { "archived" };
        text = format!(
            "Season {} of {total_seasons} ({status}).\n{text}",
            game.season.number
        );
    }
    Ok(text)
}

/// The round as plain text for the model.
fn describe(season: &Season, index: usize, names: &Names, asker: u64) -> String {
    let numbers = ledger::ledger(season);
    let round = &season.rounds[index];
    let current = &numbers[index];
    let sealed = ledger::is_sealed(season.rules, round);
    let n = |user: u64| name(names, user);
    let list = |users: &[u64]| {
        let names: Vec<&str> = users.iter().map(|&u| n(u)).collect();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };

    let mut lines = Vec::new();
    let over = ledger::is_season_over(season);
    let state = match round.winner {
        Some(winner) if over && index + 1 == season.rounds.len() => {
            format!("resolved, won by {}; season complete", n(winner))
        }
        Some(winner) => format!("resolved, won by {}", n(winner)),
        None if over => "season complete (betting closed)".to_string(),
        None if current.options_left.len() <= 1 && index + 1 == season.rounds.len() => {
            "waiting for at least 2 options before betting opens".to_string()
        }
        None if index + 1 == season.rounds.len() => "open for claims and bets".to_string(),
        None => "over".to_string(),
    };
    lines.push(format!(
        "Movie wheel, round {} of {} ({state}).",
        round.number,
        season.rounds.len()
    ));
    lines.push(help_text(season.rules));
    if season.rules == Rules::Pool {
        if sealed {
            if over {
                lines.push("Season complete — betting is closed.".to_string());
            } else if current.carried > 0 {
                lines.push(format!(
                    "Bets and the live pot are sealed until the winner is set ({} carried over from earlier rounds).",
                    current.carried
                ));
            } else {
                lines.push("Bets and the live pot are sealed until the winner is set.".to_string());
            }
        } else {
            let carried = if current.carried > 0 {
                format!(
                    ", {} of it carried over from earlier rounds",
                    current.carried
                )
            } else {
                String::new()
            };
            lines.push(format!("The pot is {}{carried}.", current.pot));
        }
    }
    // "Alice (Alien)": each option with the movie they picked, when one is set.
    let picked = |user: u64| with_movie(n(user), season.movies.get(&user).map(String::as_str));
    let options: Vec<String> = current.options_left.iter().map(|&u| picked(u)).collect();
    let options_text = if options.is_empty() {
        "none".to_string()
    } else {
        options.join(", ")
    };
    let bet_limit_text = if current.options_left.len() <= 1 {
        "Betting is closed (at least 2 options are needed).".to_string()
    } else if season.rules == Rules::Pool {
        "Each player may place 1 sealed bet.".to_string()
    } else {
        format!(
            "Each player may bet on up to {} of them.",
            current.max_bets()
        )
    };
    lines.push(format!(
        "Options left on the wheel ({}), with the movie each picked: {}. {bet_limit_text}",
        options.len(),
        options_text,
    ));
    let winners: Vec<String> = season
        .rounds
        .iter()
        .filter_map(|r| {
            r.winner
                .map(|w| format!("round {}: {}", r.number, picked(w)))
        })
        .collect();
    if !winners.is_empty() {
        lines.push(format!("Winners so far: {}.", winners.join(", ")));
    }

    let mut standings: Vec<_> = current.standings.iter().collect();
    standings.sort_by_key(|s| std::cmp::Reverse(s.money));
    if standings.is_empty() {
        lines.push("Nobody has played yet.".to_string());
    } else if sealed {
        lines.push("Players (money at the start of the round, sealed bet status):".to_string());
        for s in standings {
            let status = if s.bet > 0 {
                "bet sealed"
            } else if round.claims.contains(&s.user) {
                "no bet yet"
            } else {
                "not claimed"
            };
            let mut line = format!("- {}: {}, {status}", n(s.user), s.money);
            if s.user == asker {
                line.push_str(" (the asker)");
            }
            lines.push(line);
        }
    } else {
        lines.push("Players (money at the start of the round, bet this round):".to_string());
        for s in standings {
            let mut line = format!(
                "- {}: {}, bet {} ({}%)",
                n(s.user),
                s.money,
                s.bet,
                s.bet_percent
            );
            if s.tax > 0 {
                line.push_str(&format!(", taxed {}", s.tax));
            }
            if s.user == asker {
                line.push_str(" (the asker)");
            }
            lines.push(line);
        }
    }

    lines.push(format!("Claimed this round: {}.", list(&round.claims)));
    if sealed {
        if round.bets.is_empty() {
            lines.push(if over {
                "No bets placed (season complete — betting is closed).".to_string()
            } else {
                "No bets placed yet this round (bets are sealed until the winner is set)."
                    .to_string()
            });
        } else {
            lines.push(format!(
                "Bets are sealed until the winner is set ({} placed). Do not guess or reveal individual picks or amounts.",
                count(round.bets.len(), "sealed bet")
            ));
        }
    } else if round.bets.is_empty() {
        lines.push("No bets this round.".to_string());
    } else {
        lines.push("Bets:".to_string());
        for bet in &round.bets {
            lines.push(format!("- {} on {}: {}", n(bet.by), n(bet.on), bet.amount));
        }
        if round.winner.is_none() {
            for &option in &current.options_left {
                if let Some(odds) = current.odds(option) {
                    lines.push(format!("{} pays ×{odds:.1} right now.", n(option)));
                }
            }
        }
    }
    let results = outcomes(round, current);
    if !results.is_empty() {
        lines.push("Outcome:".to_string());
        for o in results {
            let what = match o.kind {
                OutcomeKind::Won => "won",
                OutcomeKind::Lost => "lost",
                OutcomeKind::Taxed => "taxed",
            };
            lines.push(format!(
                "- {} {what} {} ({} → {})",
                n(o.user),
                o.amount.unsigned_abs(),
                o.before,
                o.after
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::wheel::ledger::{Bet, Round};

    #[test]
    fn describes_a_round() {
        let names: Names = [(1, "Alice"), (2, "Bob"), (3, "Charlie")]
            .into_iter()
            .map(|(id, name)| (id, name.to_string()))
            .collect();
        let season = Season {
            id: 1,
            number: 1,
            rules: Default::default(),
            options: vec![1, 2, 3],
            movies: [(2, "Alien".to_string()), (3, "Heat".to_string())].into(),
            rounds: vec![
                Round {
                    id: 1,
                    number: 1,
                    winner: Some(2),
                    claims: vec![1, 2, 3],
                    bets: vec![Bet {
                        by: 1,
                        on: 2,
                        amount: 20,
                    }],
                },
                Round {
                    id: 2,
                    number: 2,
                    winner: None,
                    claims: vec![1],
                    bets: vec![Bet {
                        by: 1,
                        on: 3,
                        amount: 30,
                    }],
                },
            ],
        };
        let text = describe(&season, 1, &names, 1);
        assert!(text.starts_with("Movie wheel, round 2 of 2 (open for claims and bets)."));
        assert!(text.contains(
            "Options left on the wheel (2), with the movie each picked: Alice, Charlie (Heat)."
        ));
        assert!(text.contains("Winners so far: round 1: Bob (Alien)."));
        assert!(text.contains("- Alice: 240, bet 30 (12%) (the asker)"));
        assert!(text.contains("- Bob: 70, bet 0 (0%), taxed 21"));
        assert!(text.contains("- Alice on Charlie: 30"));

        let first = describe(&season, 0, &names, 1);
        assert!(first.contains("(resolved, won by Bob)"));
        assert!(first.contains("- Alice won 40 (100 → 140)"));
        assert!(first.contains("- Bob taxed 30 (100 → 70)"));
    }

    #[test]
    fn describes_sealed_pool_round_without_leaking_bets_and_reveals_once_resolved() {
        let names: Names = [(1, "Alice"), (2, "Bob"), (3, "Charlie")]
            .into_iter()
            .map(|(id, name)| (id, name.to_string()))
            .collect();
        let mut season = Season {
            id: 2,
            number: 2,
            rules: Rules::Pool,
            options: vec![1, 2, 3],
            movies: [(2, "Alien".to_string()), (3, "Heat".to_string())].into(),
            rounds: vec![Round {
                id: 10,
                number: 1,
                winner: None,
                claims: vec![1, 2, 3],
                // Unique bet amounts that must NEVER leak while open.
                bets: vec![
                    Bet {
                        by: 1,
                        on: 3,
                        amount: 173,
                    },
                    Bet {
                        by: 2,
                        on: 1,
                        amount: 289,
                    },
                ],
            }],
        };

        let open_text = describe(&season, 0, &names, 1);
        assert!(
            open_text.contains("sealed until the winner is set"),
            "{open_text}"
        );
        assert!(
            open_text.contains("- Alice: 600, bet sealed (the asker)"),
            "{open_text}"
        );
        assert!(open_text.contains("- Bob: 600, bet sealed"), "{open_text}");
        assert!(
            open_text.contains("- Charlie: 600, no bet yet"),
            "{open_text}"
        );
        assert!(open_text.contains("2 sealed bets placed"), "{open_text}");
        // Must NEVER leak picks, amounts, percentages, projected tax (180), live pot (642), or odds!
        for secret in [
            "173",
            "289",
            "642",
            "180",
            "Alice on Charlie",
            "Bob on Alice",
            "pays ×",
            "taxed",
        ] {
            assert!(
                !open_text.contains(secret),
                "chat tool leaked {secret:?} in sealed round:\n{open_text}"
            );
        }

        // Once resolved, pot, bets, and outcomes are fully revealed.
        season.rounds[0].winner = Some(3);
        let resolved_text = describe(&season, 0, &names, 1);
        assert!(
            resolved_text.contains("(resolved, won by Charlie)"),
            "{resolved_text}"
        );
        assert!(resolved_text.contains("The pot is 642."), "{resolved_text}");
        assert!(
            resolved_text.contains("- Alice on Charlie: 173"),
            "{resolved_text}"
        );
        assert!(
            resolved_text.contains("- Bob on Alice: 289"),
            "{resolved_text}"
        );
        assert!(
            resolved_text.contains("- Charlie taxed 180"),
            "{resolved_text}"
        );

        // Fresh 1-option Pool round reports waiting state rather than "open for claims and bets".
        let fresh_one = Season {
            id: 3,
            number: 3,
            rules: Rules::Pool,
            options: vec![1],
            movies: Default::default(),
            rounds: vec![Round {
                id: 20,
                number: 1,
                winner: None,
                claims: vec![1],
                bets: vec![],
            }],
        };
        let one_text = describe(&fresh_one, 0, &names, 1);
        assert!(
            one_text.contains("waiting for at least 2 options before betting opens"),
            "{one_text}"
        );
        assert!(!one_text.contains("open for claims and bets"), "{one_text}");

        // Trailing open round on an already-completed season doesn't contradict itself.
        let trailing_done = Season {
            id: 4,
            number: 4,
            rules: Rules::Pool,
            options: vec![1, 2],
            movies: Default::default(),
            rounds: vec![
                Round {
                    id: 30,
                    number: 1,
                    winner: Some(1),
                    claims: vec![1, 2],
                    bets: vec![],
                },
                Round {
                    id: 31,
                    number: 2,
                    winner: None,
                    claims: vec![1],
                    bets: vec![],
                },
            ],
        };
        let done_text = describe(&trailing_done, 1, &names, 1);
        assert!(
            done_text.contains("season complete (betting closed)"),
            "{done_text}"
        );
        assert!(
            done_text.contains("Season complete — betting is closed."),
            "{done_text}"
        );
        assert!(
            done_text.contains("No bets placed (season complete — betting is closed)."),
            "{done_text}"
        );
        assert!(
            !done_text.contains("Bets and the live pot are sealed until the winner is set"),
            "{done_text}"
        );
    }
}
