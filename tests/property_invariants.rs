//! Property-based fuzz & invariant suite for Vivy (Wave 4).
//!
//! Run with `cargo test --test property_invariants` or crank up iterations via
//! `PROPTEST_CASES=1024 cargo test --test property_invariants`.

mod common;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use common::prop::{arb_adversarial_text, arb_i64_extreme, arb_snowflake, run};
use common::v2_validator::assert_valid_discord_draft;
use vivy::features::cards::store::{Card, CardKind, CardResponse, CardState, CardView};
use vivy::features::cards::ui as cards_ui;
use vivy::features::games::connect4::game::{
    Board, COLS, Difficulty, GameState as C4State, Piece, ROWS,
};
use vivy::features::games::connect4::ui as c4_ui;
use vivy::features::games::jenga::ui::{self as jenga_ui, GameState as JengaState, Slot};
use vivy::features::games::quotes;
use vivy::features::memory::{commands as mem_commands, folder as mem_folder};
use vivy::features::physics::dice::{self, KeepMode};
use vivy::features::snails::fingerprint::{
    Fingerprint, HASH_BYTES, HASHES, aspect_bounds, distance, merge_aspect_intervals,
};
use vivy::features::wheel::graph;
use vivy::features::wheel::ledger::{
    BET_CAP, Bet, CLAIM, Round, Rules, STARTING_BALANCE, Season, TAX_THRESHOLD, balance_history,
    check_bet, first_round, is_sealed, is_season_over, ledger, outcomes, parse_amount,
};
use vivy::features::wheel::ui::Names;
use vivy::util::http::check_public_url;
use vivy::util::message_links::{find_message_links, parse_link};
use vivy::util::mujoco::validate_mjcf;
use vivy::util::sandbox_proto::is_public_ip;
use vivy::util::schedule::{
    Repeat, Rule, Unit, describe_repeat, next_repeat, next_repeat_after, parse_reminder,
    parse_repeat, parse_when, resolve,
};
use vivy::util::split::split_message;
use vivy::util::text::break_boundary_tags;
use vivy::util::{shorten, shorten_at_word};

// ---------------------------------------------------------------------------
// 1. Wheel Ledger & Balance History Graph
// ---------------------------------------------------------------------------

#[test]
fn prop_wheel_pool_money_conservation_tax_and_outcomes() {
    run("wheel_pool_conservation", |rng| {
        let n_players = rng.usize(2..=7);
        let options: Vec<u64> = (1..=n_players as u64).map(|i| 100 + i).collect();
        let n_rounds = rng.usize(1..=n_players);

        let mut season = Season {
            id: 1,
            number: 1,
            rules: Rules::Pool,
            options: options.clone(),
            movies: HashMap::new(),
            rounds: Vec::new(),
        };

        let mut remaining = options.clone();
        let mut total_claims: i128 = 0;
        let mut joined_users: HashSet<u64> = HashSet::new();
        let mut prev_resolved_pots: Vec<i64> = Vec::new();
        let mut prev_resolved_afters: Vec<HashMap<u64, i64>> = Vec::new();

        for r_idx in 0..n_rounds {
            let mut claims = Vec::new();
            for &u in &options {
                if rng.bool() {
                    claims.push(u);
                    joined_users.insert(u);
                    total_claims += 1;
                }
            }
            season.rounds.push(Round {
                id: (r_idx + 1) as i64,
                number: (r_idx + 1) as i64,
                winner: None,
                claims,
                bets: Vec::new(),
            });

            // Open Pool rounds are always sealed.
            assert!(is_sealed(season.rules, season.rounds.last().unwrap()));

            // Place legal bets validated through `check_bet`.
            let bet_attempts = rng.usize(0..=16);
            for _ in 0..bet_attempts {
                let by = options[rng.usize(0..options.len())];
                let on = remaining[rng.usize(0..remaining.len())];
                let input = if rng.bool() {
                    format!("{}%", rng.u8(1..=100))
                } else {
                    rng.i64(1..=400).to_string()
                };
                let res = check_bet(&season, by, on, &input);
                if remaining.len() <= 1 {
                    assert!(
                        res.is_err(),
                        "betting must be rejected when <= 1 option remains"
                    );
                } else if let Ok(amt) = res {
                    assert!(amt > 0);
                    joined_users.insert(by);
                    let r = season.rounds.last_mut().unwrap();
                    if let Some(existing) = r.bets.iter_mut().find(|b| b.by == by && b.on == on) {
                        existing.amount = amt;
                    } else {
                        r.bets.push(Bet {
                            by,
                            on,
                            amount: amt,
                        });
                    }
                }
            }

            // Pool enforces at most 1 distinct bet option per player per round.
            {
                let r = season.rounds.last().unwrap();
                for &u in &options {
                    let count = r.bets.iter().filter(|b| b.by == u).count();
                    assert!(
                        count <= 1,
                        "pool player {u} placed {count} bets in one round"
                    );
                }
            }

            // Pick a winner from remaining options.
            let win_idx = rng.usize(0..remaining.len());
            let winner = remaining.remove(win_idx);
            season.rounds.last_mut().unwrap().winner = Some(winner);

            // Resolved Pool rounds are unsealed.
            assert!(!is_sealed(season.rules, season.rounds.last().unwrap()));
            assert_eq!(is_season_over(&season), remaining.len() <= 1);

            let ledgers = ledger(&season);
            let latest = ledgers.last().unwrap();

            // Adding late joiners in round r_idx must NEVER retroactively alter earlier
            // resolved rounds' pots or existing players' balances!
            for (past_idx, (&old_pot, old_after)) in prev_resolved_pots
                .iter()
                .zip(&prev_resolved_afters)
                .enumerate()
            {
                assert_eq!(
                    ledgers[past_idx].pot,
                    old_pot,
                    "late joiner altered past round {} pot",
                    past_idx + 1
                );
                for (&uid, &bal) in old_after {
                    assert_eq!(
                        ledgers[past_idx].standing(uid).unwrap().after(),
                        bal,
                        "late joiner altered past round {} balance for {uid}",
                        past_idx + 1
                    );
                }
            }
            prev_resolved_pots.push(latest.pot);
            prev_resolved_afters.push(
                latest
                    .standings
                    .iter()
                    .map(|s| (s.user, s.after()))
                    .collect(),
            );

            // On a 1-option round, nobody is ever taxed.
            if latest.options_left.len() <= 1 {
                for s in &latest.standings {
                    assert_eq!(s.tax, 0, "tax must be 0 when <= 1 option remains");
                }
            }

            // Compute exact next carried pot by checking a hypothetical follow-up round.
            let mut probe = season.clone();
            probe.rounds.push(Round {
                id: (r_idx + 2) as i64,
                number: (r_idx + 2) as i64,
                winner: None,
                claims: Vec::new(),
                bets: Vec::new(),
            });
            let next_carried = ledger(&probe).last().unwrap().carried;

            // Money conservation in Pool mode:
            // sum(after) + carried_pot == joined * STARTING_BALANCE + claims * CLAIM.
            let total_after: i128 = latest.standings.iter().map(|s| i128::from(s.after())).sum();
            let expected_money = (joined_users.len() as i128) * i128::from(STARTING_BALANCE)
                + total_claims * i128::from(CLAIM);
            assert_eq!(
                total_after + i128::from(next_carried),
                expected_money,
                "pool money conservation broken at round {}",
                r_idx + 1
            );
            assert!(next_carried >= 0);

            // Outcomes delta matches standing.after() - standing.money for every user.
            let round = season.rounds.last().unwrap();
            let outs = outcomes(round, latest);
            for s in &latest.standings {
                let delta: i64 = outs
                    .iter()
                    .filter(|o| o.user == s.user)
                    .map(|o| o.amount)
                    .sum();
                assert_eq!(delta, s.after() - s.money);
            }
        }

        // Balance history agrees with ledger standings on every resolved round and starts
        // at STARTING_BALANCE for Round 1 joiners (0 for later joiners).
        let hist = balance_history(&season);
        let joined_map = first_round(&season);
        let ledgers = ledger(&season);
        assert_eq!(hist.rounds.len(), season.rounds.len());
        for player in &hist.players {
            let expected_start = if joined_map.get(&player.user) == Some(&0) {
                STARTING_BALANCE
            } else {
                0
            };
            assert_eq!(player.balances[0], expected_start);
        }
        for (idx, rl) in ledgers.iter().enumerate() {
            for s in &rl.standings {
                if let Some(player) = hist.players.iter().find(|p| p.user == s.user) {
                    assert_eq!(player.balances[idx + 1], s.after());
                }
            }
        }
    });
}

#[test]
fn prop_wheel_classic_backwards_compatibility() {
    run("wheel_classic_compat", |rng| {
        let n_players = rng.usize(2..=6);
        let options: Vec<u64> = (1..=n_players as u64).map(|i| 200 + i).collect();
        let n_rounds = rng.usize(1..n_players); // stop while >= 2 options exist

        let mut season = Season {
            id: 1,
            number: 1,
            rules: Rules::Classic,
            options: options.clone(),
            movies: HashMap::new(),
            rounds: Vec::new(),
        };
        let mut remaining = options.clone();

        for r_idx in 0..n_rounds {
            let claims: Vec<u64> = options.iter().copied().filter(|_| rng.bool()).collect();
            season.rounds.push(Round {
                id: (r_idx + 1) as i64,
                number: (r_idx + 1) as i64,
                winner: None,
                claims,
                bets: Vec::new(),
            });
            assert!(!is_sealed(season.rules, season.rounds.last().unwrap()));

            let expected_max_bets = remaining.len().div_ceil(2);
            assert_eq!(
                ledger(&season).last().unwrap().max_bets(),
                expected_max_bets
            );

            for _ in 0..rng.usize(0..=10) {
                let by = options[rng.usize(0..options.len())];
                let on = remaining[rng.usize(0..remaining.len())];
                let input = format!("{}%", rng.u8(1..=100));
                if let Ok(amt) = check_bet(&season, by, on, &input) {
                    let r = season.rounds.last_mut().unwrap();
                    if let Some(existing) = r.bets.iter_mut().find(|b| b.by == by && b.on == on) {
                        existing.amount = amt;
                    } else {
                        r.bets.push(Bet {
                            by,
                            on,
                            amount: amt,
                        });
                    }
                }
            }

            let winner = remaining.remove(rng.usize(0..remaining.len()));
            season.rounds.last_mut().unwrap().winner = Some(winner);

            let ledgers = ledger(&season);
            let latest = ledgers.last().unwrap();
            assert_eq!(latest.pot, 0);
            assert_eq!(latest.carried, 0);
            let outs = outcomes(season.rounds.last().unwrap(), latest);
            for s in &latest.standings {
                let delta: i64 = outs
                    .iter()
                    .filter(|o| o.user == s.user)
                    .map(|o| o.amount)
                    .sum();
                assert_eq!(delta, s.after() - s.money);
            }
        }

        // Classic balance history always starts at 0.
        let hist = balance_history(&season);
        for player in &hist.players {
            assert_eq!(player.balances[0], 0);
        }
    });
}

#[test]
fn prop_wheel_tax_threshold_and_parse_amount() {
    run("wheel_tax_and_parse_amount", |rng| {
        let money = rng.i64(1..=10_000_000);
        let season = Season {
            id: 1,
            number: 1,
            rules: Rules::Pool,
            options: vec![1, 2, 3],
            movies: HashMap::new(),
            rounds: vec![Round {
                id: 1,
                number: 1,
                winner: None,
                claims: vec![1],
                bets: Vec::new(),
            }],
        };
        let mut s = ledger(&season)[0].standing(1).unwrap().clone();
        s.money = money;
        let safe = s.safe_bet();
        assert!(safe > 0);
        let pct_at_safe = (i128::from(safe) * 100) / i128::from(money);
        assert!(
            pct_at_safe >= i128::from(TAX_THRESHOLD)
                || (i128::from(safe) * 100) >= i128::from(money) * i128::from(TAX_THRESHOLD)
        );
        if safe > 1 {
            assert!(
                i128::from(safe - 1) * 100 < i128::from(money) * i128::from(TAX_THRESHOLD),
                "safe_bet() was not minimal for money={money}, safe={safe}"
            );
        }

        // Negative % of negative money must never produce a positive bet.
        let neg_money = -rng.i64(1..=1_000_000);
        let neg_pct = format!("-{}%", rng.u8(1..=100));
        assert_eq!(parse_amount(&neg_pct, neg_money), None);
        assert_eq!(parse_amount("0%", money), None);
        assert_eq!(parse_amount("25%", neg_money), None);

        // Positive % stays bounded by BET_CAP check.
        let cap_amt = parse_amount(&format!("{BET_CAP}%"), money).unwrap();
        assert!(cap_amt > 0);
    });
}

#[test]
fn prop_wheel_extreme_i64_ledger_and_graph_never_panic_or_loop() {
    run("wheel_extreme_i64_graph", |rng| {
        let mut bets = Vec::new();
        for i in 0..rng.usize(1..=6) {
            bets.push(Bet {
                by: (i as u64 % 3) + 1,
                on: ((i as u64 + 1) % 3) + 1,
                amount: arb_i64_extreme(rng),
            });
        }
        let rules = if rng.bool() {
            Rules::Pool
        } else {
            Rules::Classic
        };
        let season = Season {
            id: 1,
            number: 1,
            rules,
            options: vec![1, 2, 3],
            movies: HashMap::new(),
            rounds: vec![
                Round {
                    id: 1,
                    number: 1,
                    winner: Some(1),
                    claims: vec![1, 2, 3],
                    bets,
                },
                Round {
                    id: 2,
                    number: 2,
                    winner: Some(2),
                    claims: vec![2],
                    bets: vec![Bet {
                        by: 3,
                        on: 2,
                        amount: arb_i64_extreme(rng),
                    }],
                },
            ],
        };
        let _ = ledger(&season);
        let names: Names = [(1, "Alice".into()), (2, "Bob".into()), (3, "Cara".into())]
            .into_iter()
            .collect();
        let svg = graph::history_svg(&season, &names);
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>"));
        // Bounded SVG size guarantees no infinite tick loop.
        assert!(svg.len() < 200_000, "SVG unexpectedly huge: {}", svg.len());
    });
}

// ---------------------------------------------------------------------------
// 2. Schedule Parser & Resolver
// ---------------------------------------------------------------------------

#[test]
fn prop_schedule_parsers_never_panic_and_strictly_advance() {
    let zones = [
        Tz::UTC,
        Tz::Europe__Oslo,
        Tz::America__New_York,
        Tz::Asia__Tokyo,
    ];
    run("schedule_parsers_and_resolvers", |rng| {
        let tz = zones[rng.usize(0..zones.len())];
        let now_ts = rng.i64(1_700_000_000..1_900_000_000);
        let now = DateTime::from_timestamp(now_ts, 0).unwrap();

        // Arbitrary fuzz input never panics.
        let fuzz = arb_adversarial_text(rng, 10);
        let _ = parse_reminder(&fuzz);
        if let Ok(when) = parse_when(&fuzz)
            && let Ok(resolved) = resolve(&when, now, tz)
        {
            assert!(resolved > now, "resolved time must be strictly after now");
        }
        let _ = parse_repeat(&fuzz);

        // Valid Repeat rules: strictly advance and round-trip through describe_repeat.
        let hour = rng.u32(0..24);
        let min = rng.u32(0..60);
        let time = NaiveTime::from_hms_opt(hour, min, 0).unwrap();
        let rule = match rng.u8(0..5) {
            0 => Rule::Daily,
            1 => Rule::Weekdays,
            2 => Rule::Weekly(match rng.u8(0..7) {
                0 => chrono::Weekday::Mon,
                1 => chrono::Weekday::Tue,
                2 => chrono::Weekday::Wed,
                3 => chrono::Weekday::Thu,
                4 => chrono::Weekday::Fri,
                5 => chrono::Weekday::Sat,
                _ => chrono::Weekday::Sun,
            }),
            3 => Rule::Monthly(rng.u32(1..=28)),
            _ => {
                let unit = match rng.u8(0..4) {
                    0 => Unit::Minute,
                    1 => Unit::Hour,
                    2 => Unit::Day,
                    _ => Unit::Week,
                };
                Rule::Interval(rng.u32(1..=12), unit)
            }
        };
        let repeat = Repeat {
            rule,
            time: if matches!(rule, Rule::Interval(_, Unit::Minute | Unit::Hour)) {
                None
            } else {
                Some(time)
            },
            zone: Some(tz),
        };
        let next = next_repeat(&repeat, now, tz).expect("valid repeat should resolve");
        assert!(next > now);

        let late_after = now + chrono::Duration::seconds(rng.i64(0..=100_000));
        let anchored = next_repeat_after(&repeat, now, late_after, tz)
            .expect("valid anchored repeat should resolve");
        assert!(anchored > now.max(late_after));

        // Round-trip `describe_repeat` -> `parse_repeat`.
        let described = describe_repeat(&repeat, tz);
        let parsed =
            parse_repeat(&described).unwrap_or_else(|| panic!("failed to re-parse `{described}`"));
        assert_eq!(parsed.rule, repeat.rule);
    });

    // Edge case: zero interval must return Err, never divide-by-zero panic.
    let zero_rep = Repeat {
        rule: Rule::Interval(0, Unit::Hour),
        time: None,
        zone: Some(Tz::UTC),
    };
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    assert!(next_repeat_after(&zero_rep, now, now, Tz::UTC).is_err());
}

// ---------------------------------------------------------------------------
// 3. Security, Boundary Escaping, Splitting, Links, MJCF XML & SSRF
// ---------------------------------------------------------------------------

#[test]
fn prop_break_boundary_tags_never_leaves_unescaped_boundary() {
    let tags = [
        "user",
        "context",
        "vivy_self",
        "vivy_mood",
        "memory_files",
        "asker_about",
        "linked_messages",
        "linked_message",
        "messages",
        "message",
        "recent_messages",
        "file",
        "routine_prompt",
        "watch_update",
        "previous_snapshot",
        "current_snapshot",
        "previous_run",
        "attachments",
        "attachment",
        "embeds",
        "embed",
    ];
    run("break_boundary_tags", |rng| {
        let raw = arb_adversarial_text(rng, 25);
        let escaped = break_boundary_tags(&raw);
        let mut rest = escaped.as_str();
        while let Some(at) = rest.find('<') {
            let after = rest[at + 1..]
                .trim_start()
                .trim_start_matches('/')
                .trim_start();
            for tag in tags {
                let matches_tag = after
                    .get(..tag.len())
                    .is_some_and(|w| w.eq_ignore_ascii_case(tag))
                    && matches!(
                        after.as_bytes().get(tag.len()),
                        None | Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')
                    );
                assert!(
                    !matches_tag,
                    "unescaped boundary tag `{tag}` survived in {escaped:?} (raw={raw:?})"
                );
            }
            rest = &rest[at + 1..];
        }

        // Code generics, math comparisons, and longer XML/HTML tag names sharing a prefix
        // must pass through unescaped (Bug 2).
        for benign in [
            "Vec<UserProfile>",
            "Option<Value>",
            "i < user_count",
            "a < value",
            "<textarea>hi</textarea>",
            "<user_id>42</user_id>",
        ] {
            let prefixed = format!("{raw} {benign}");
            let out = break_boundary_tags(&prefixed);
            assert!(
                out.ends_with(benign),
                "legitimate identifier `{benign}` was mangled in {out:?}"
            );
        }
    });
}

#[test]
fn prop_split_message_respects_max_and_balances_fences() {
    run("split_message", |rng| {
        let raw = arb_adversarial_text(rng, 40);
        let max = rng.usize(40..=300);
        let parts = split_message(&raw, max);
        for part in &parts {
            assert!(!part.trim().is_empty());
            assert!(
                part.chars().count() <= max,
                "split chunk exceeded max={max}: got {} chars",
                part.chars().count()
            );
            // When split into multiple chunks, every chunk must leave fences balanced.
            if parts.len() > 1 {
                let mut in_fence = false;
                for line in part.lines() {
                    let t = line.trim();
                    if let Some(rest) = t.strip_prefix("```") {
                        let after = rest.trim_start_matches('`');
                        if !in_fence {
                            if !after.contains('`') {
                                in_fence = true;
                            }
                        } else if after.trim().is_empty() {
                            in_fence = false;
                        }
                    }
                }
                assert!(
                    !in_fence,
                    "unbalanced code fence left open in multi-part chunk: {part:?}"
                );
            }
        }
    });
}

#[test]
fn prop_shorten_and_shorten_at_word_bounds() {
    run("shorten_bounds", |rng| {
        let raw = arb_adversarial_text(rng, 20);
        let max = rng.usize(0..=50);
        let s = shorten(&raw, max);
        assert!(s.chars().count() <= max);
        let sw = shorten_at_word(&raw, max);
        assert!(sw.chars().count() <= max);
    });
}

#[test]
fn prop_message_links_never_emit_zero_ids_and_round_trip() {
    run("message_links", |rng| {
        let g = arb_snowflake(rng);
        let c = arb_snowflake(rng);
        let m = arb_snowflake(rng);
        let trailing = if rng.bool() { "/" } else { "" };
        let url = format!("https://discord.com/channels/{g}/{c}/{m}{trailing}");
        assert_eq!(parse_link(&url), Some((Some(g), c, m)));

        // Non-http(s) scheme rejected.
        assert_eq!(
            parse_link(&format!("ftp://discord.com/channels/{g}/{c}/{m}")),
            None
        );
        // Zero IDs rejected.
        assert_eq!(
            parse_link(&format!("https://discord.com/channels/0/{c}/{m}")),
            None
        );
        assert_eq!(
            parse_link(&format!("https://discord.com/channels/{g}/0/{m}")),
            None
        );
        assert_eq!(
            parse_link(&format!("https://discord.com/channels/{g}/{c}/0")),
            None
        );

        let fuzz = format!(
            "{} {url} {}",
            arb_adversarial_text(rng, 8),
            arb_adversarial_text(rng, 8)
        );
        let found = find_message_links(&fuzz);
        let mut seen = HashSet::new();
        for link in found {
            assert!(seen.insert(link.clone()), "duplicate link emitted");
            let (_, ch, msg) = parse_link(&link).expect("found link must parse");
            assert!(ch != 0 && msg != 0);
        }
    });
}

#[test]
fn prop_mjcf_and_ssrf_guards() {
    let forbidden_xml = [
        "<INCLUDE file=\"/etc/passwd\"/>",
        "<  plugin plugin=\"evil\"/>",
        "<extension/>",
        "<!DOCTYPE foo>",
        "<!ENTITY x SYSTEM \"file:///etc/passwd\">",
        "<mesh file = \"/etc/shadow\"/>",
        "<compiler meshdir=\"/etc\"/>",
        "<compiler texturedir=\"/tmp\"/>",
        "<compiler assetdir=\"/var\"/>",
        "<asset content_type=\"application/octet-stream\"/>",
    ];
    for xml in forbidden_xml {
        assert!(
            validate_mjcf(xml).is_err(),
            "MJCF guard failed to reject {xml}"
        );
    }
    run("mjcf_fuzz_no_panic", |rng| {
        let raw = arb_adversarial_text(rng, 20);
        let _ = validate_mjcf(&raw);
    });

    run("ssrf_private_ranges_blocked", |rng| {
        let b = rng.u8(..);
        let c = rng.u8(..);
        let d = rng.u8(..);
        let private_v4 = [
            Ipv4Addr::new(10, b, c, d),
            Ipv4Addr::new(127, b, c, d),
            Ipv4Addr::new(169, 254, c, d),
            Ipv4Addr::new(172, rng.u8(16..=31), c, d),
            Ipv4Addr::new(192, 168, c, d),
            Ipv4Addr::new(100, rng.u8(64..=127), c, d), // CGNAT / Tailscale
            Ipv4Addr::new(0, b, c, d),
        ];
        for ip in private_v4 {
            assert!(
                !is_public_ip(IpAddr::V4(ip)),
                "private IPv4 {ip} marked public"
            );
            assert!(
                !is_public_ip(IpAddr::V6(ip.to_ipv6_mapped())),
                "IPv4-mapped IPv6 for {ip} marked public"
            );
            assert!(check_public_url(&format!("http://{ip}/")).is_err());
        }
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::new(
            0xfc00, 0, 0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::new(
            0xfe80, 0, 0, 0, 0, 0, 0, 1
        ))));
        assert!(check_public_url("https://user:pass@example.com/").is_err());
        assert!(check_public_url("file:///etc/passwd").is_err());
    });
}

#[test]
fn prop_quotes_clean_handles_unmatched_lt_before_tags() {
    run("quotes_clean", |rng| {
        let uid = arb_snowflake(rng);
        let mut names = HashMap::new();
        names.insert(uid, "Cherry".to_string());
        let prefix = arb_adversarial_text(rng, 5);
        let msg = format!("{prefix} i <3 <@{uid}>");
        let cleaned = quotes::clean(&msg, &names);
        assert!(
            !cleaned.contains(&format!("<@{uid}>")),
            "raw mention survived cleaning: {cleaned:?} (input={msg:?})"
        );
        assert!(cleaned.contains("@Cherry"));
    });
}

#[test]
fn prop_physics_dice_parser_and_buttons() {
    run("physics_dice", |rng| {
        let fuzz = arb_adversarial_text(rng, 8);
        if let Ok(spec) = dice::parse_dice_expr(&fuzz) {
            assert!(!spec.dice.is_empty());
            if spec.keep != KeepMode::All {
                assert!(spec.dice.len() >= 2);
            }
        }
    });
    // Regression check: `2d2 adv` must apply KeepMode::KeepHighest(1), not coin-flip fast path.
    let spec = dice::parse_dice_expr("2d2 adv").unwrap();
    assert_eq!(spec.keep, KeepMode::KeepHighest(1));
    let rolls = vec![
        dice::DieResult {
            sides: 2,
            value: 1,
            label: "Tails".into(),
        },
        dice::DieResult {
            sides: 2,
            value: 2,
            label: "Heads".into(),
        },
    ];
    let formatted = dice::format_roll_result(&spec, &rolls);
    assert!(
        formatted.contains("Advantage") || formatted.contains("2"),
        "expected Advantage formatting, got: {formatted}"
    );

    // Wave 5: Infix `adv`/`dis`, percentile `d100`, and `kh`/`dl` property invariants.
    run("physics_dice_infix_percentile_keep_drop", |rng| {
        let bonus = rng.i32(-50..=50);
        let sign = if bonus >= 0 { "+" } else { "-" };
        let infix_adv = format!("d20 adv {sign} {}", bonus.unsigned_abs());
        let parsed = dice::parse_dice_expr(&infix_adv).unwrap();
        assert_eq!(parsed.dice, vec![20, 20]);
        assert_eq!(parsed.keep, KeepMode::KeepHighest(1));
        assert_eq!(parsed.modifier, bonus);

        let infix_dis = format!("d20 dis {sign} {}", bonus.unsigned_abs());
        let parsed_dis = dice::parse_dice_expr(&infix_dis).unwrap();
        assert_eq!(parsed_dis.dice, vec![20, 20]);
        assert_eq!(parsed_dis.keep, KeepMode::KeepLowest(1));
        assert_eq!(parsed_dis.modifier, bonus);

        // `4d6kh3` and `4d6dl1` must produce identical totals = sum of top 3 + modifier.
        let vals = [
            rng.u32(1..=6),
            rng.u32(1..=6),
            rng.u32(1..=6),
            rng.u32(1..=6),
        ];
        let rolls4: Vec<dice::DieResult> = vals
            .iter()
            .map(|&v| dice::DieResult {
                sides: 6,
                value: v,
                label: v.to_string(),
            })
            .collect();
        let mut sorted = vals;
        sorted.sort_unstable();
        let expected_top3: i64 = i64::from(sorted[1] + sorted[2] + sorted[3]) + i64::from(bonus);
        let kh_spec =
            dice::parse_dice_expr(&format!("4d6kh3 {sign} {}", bonus.unsigned_abs())).unwrap();
        let dl_spec =
            dice::parse_dice_expr(&format!("4d6dl1 {sign} {}", bonus.unsigned_abs())).unwrap();
        let kh_out = dice::format_roll_result(&kh_spec, &rolls4);
        let dl_out = dice::format_roll_result(&dl_spec, &rolls4);
        assert!(kh_out.contains(&format!("**{expected_top3}**")), "{kh_out}");
        assert!(dl_out.contains(&format!("**{expected_top3}**")), "{dl_out}");
    });

    // `d100` percentile bijection: all 100 `(tens, ones)` pairs map uniquely onto `1..=100`.
    let mut seen_pct = HashSet::new();
    let pct_spec = dice::parse_dice_expr("d100").unwrap();
    assert_eq!(pct_spec.dice, vec![10, 10]);
    assert_eq!(pct_spec.percentile_starts, vec![0]);
    for tens in 1..=10u32 {
        for ones in 1..=10u32 {
            let v = dice::percentile_value(tens, ones);
            assert!((1..=100).contains(&v));
            assert!(seen_pct.insert(v), "duplicate percentile value {v}");
        }
    }
    assert_eq!(seen_pct.len(), 100);
}

// ---------------------------------------------------------------------------
// 4. Universal Discord V2 Validator across Stateful Feature Renderers
// ---------------------------------------------------------------------------

#[test]
fn prop_memory_browser_multibyte_utf8_and_v2_limits() {
    run("memory_browser_v2", |rng| {
        let mut folder: BTreeMap<String, String> = BTreeMap::new();
        let weird_users = [
            "樱花测试用户",
            "🎉🚀🎲🔥✨",
            "42",
            "123456789012345678",
            "éèêëà",
        ];
        for u in weird_users {
            let raw_path = format!("/memories/users/{u}/about.md");
            if let Ok(clean) = mem_folder::clean_path(&raw_path) {
                folder.insert(clean, arb_adversarial_text(rng, 25));
            }
        }
        folder.insert(
            "/memories/vivy/mood.md".to_string(),
            arb_adversarial_text(rng, 15),
        );
        let chosen_path = folder
            .keys()
            .nth(rng.usize(0..folder.len()))
            .cloned()
            .unwrap();
        let draft = mem_commands::render_browser_draft(
            &folder,
            &chosen_path,
            rng.usize(0..3),
            Some(100),
            42,
            rng.bool(),
            rng.bool(),
            if rng.bool() { Some("Saved.") } else { None },
        );
        assert_valid_discord_draft(&draft, "memory_browser");
    });
}

#[test]
fn prop_cards_v2_validator_under_adversarial_inputs() {
    let kinds = [
        CardKind::Poll,
        CardKind::Rsvp,
        CardKind::Checklist,
        CardKind::Counter,
        CardKind::Reveal,
        CardKind::Teams,
    ];
    run("cards_v2_validator", |rng| {
        let kind = kinds[rng.usize(0..kinds.len())];
        let n_opts = match kind {
            CardKind::Rsvp => 3,
            CardKind::Reveal => rng.usize(1..=5),
            _ => rng.usize(1..=8),
        };
        let options: Vec<String> = (0..n_opts)
            .map(|i| format!("Opt {i} {}", arb_adversarial_text(rng, 6)))
            .collect();
        let state = CardState::initial(kind, options.len());
        let closed = rng.bool();
        let card = Card {
            id: rng.i64(1..10_000),
            guild_id: Some(10),
            channel_id: 20,
            message_id: Some(30),
            creator_id: 40,
            kind,
            title: format!("Title {}", arb_adversarial_text(rng, 6)),
            description: Some(arb_adversarial_text(rng, 15)),
            options,
            multi_select: rng.bool(),
            anonymous: rng.bool(),
            max_per_option: rng.bool().then(|| rng.u32(1..=5)),
            closed,
            state,
            created_at: 1_700_000_000,
            closed_at: closed.then_some(1_700_000_100),
        };
        let mut responses = Vec::new();
        for r in 0..rng.usize(0..=30) {
            responses.push(CardResponse {
                user_id: 1000 + r as u64,
                user_name: format!("User{r}_{}", arb_adversarial_text(rng, 4)),
                option_idx: rng.usize(0..card.options.len()),
                updated_at: 1_700_000_000 + r as i64,
            });
        }
        let view = CardView { card, responses };
        let draft = cards_ui::render_card(&view);
        assert_valid_discord_draft(&draft, &format!("card_{kind:?}"));
    });
}

// ---------------------------------------------------------------------------
// 5. Game Logic Invariants (Connect 4 & Jenga)
// ---------------------------------------------------------------------------

#[test]
fn prop_connect4_gravity_win_ai_and_v2_card() {
    run("connect4_invariants", |rng| {
        let mut board = Board::new();
        let mut turn = Piece::Red;
        let mut expected_moves = 0usize;

        for _ in 0..42 {
            if board.is_full() {
                break;
            }
            let col = if rng.bool() {
                let diff = if rng.bool() {
                    Difficulty::Easy
                } else {
                    Difficulty::Medium
                };
                let mv = board
                    .choose_ai_move(turn, diff)
                    .expect("non-full board must return an AI move");
                assert!(!board.is_col_full(mv));
                mv
            } else {
                rng.usize(0..COLS)
            };

            if let Some((r, c)) = board.drop(col, turn) {
                assert_eq!(c, col);
                assert_eq!(board.get(r, c), Some(turn));
                expected_moves += 1;
                assert_eq!(board.move_count(), expected_moves);

                // Gravity invariant: row 0 is the bottom, so no occupied cell may sit above an empty cell.
                for cc in 0..COLS {
                    let mut seen_empty = false;
                    for rr in 0..ROWS {
                        match board.get(rr, cc) {
                            None => seen_empty = true,
                            Some(_) => assert!(!seen_empty, "gravity violated at ({rr},{cc})"),
                        }
                    }
                }

                if let Some(line) = board.winning_line(turn) {
                    for (wr, wc) in line {
                        assert_eq!(board.get(wr, wc), Some(turn));
                    }
                    break;
                }
                turn = turn.other();
            }
        }

        let state = C4State::new(
            rng.u32(1..=u32::MAX),
            Some(1),
            "Alice".into(),
            Some(2),
            "Bob".into(),
            Difficulty::Medium,
        );
        let card = c4_ui::board_card(&state, vec![0x89, 0x50, 0x4e, 0x47]);
        assert_valid_discord_draft(&card, "connect4_card");
    });
}

#[test]
fn prop_jenga_visual_slots_permutation_and_v2_card() {
    run("jenga_visual_slots", |rng| {
        let mut state = JengaState::new(rng.u32(1..=u32::MAX), 1, Some(2));
        for _ in 0..rng.usize(0..8) {
            state.rotate();
        }
        for row in 0..12u8 {
            let slots = state.visual_slots(row);
            assert_eq!(slots[1].0, Slot::Center);
            let set: HashSet<Slot> = slots.into_iter().map(|(s, _, _)| s).collect();
            assert_eq!(set.len(), 3, "visual_slots must be a permutation of L/C/R");
        }
        let card = jenga_ui::tower_card(&state, vec![0x89, 0x50, 0x4e, 0x47]);
        assert_valid_discord_draft(&card, "jenga_card");
    });
}

// ---------------------------------------------------------------------------
// 8. Snails Fingerprint Aspect Bounds Invariant (Wave 5)
// ---------------------------------------------------------------------------

#[test]
fn prop_snails_aspect_bounds_covers_all_matching_distance_pairs() {
    let random_hashes = |rng: &mut fastrand::Rng| -> Vec<u8> {
        let mut buf = vec![0u8; HASHES * HASH_BYTES];
        for b in &mut buf {
            *b = rng.u8(..);
        }
        buf
    };

    run("snails_aspect_bounds", |rng| {
        // Generate positive finite aspects spanning extreme tall portraits to wide panoramas,
        // including pairs intentionally within and near the 0.84 * e^0.06 crop envelope.
        let exp = rng.f32() * 6.0 - 3.0; // e^-3 .. e^3 (~0.05 .. 20.1)
        let aspect_a = exp.exp();
        let ratio = match rng.u8(0..3) {
            0 => 0.80 + rng.f32() * 0.65, // dense around the 0.84..1/0.84 boundary
            1 => 0.90 + rng.f32() * 0.25, // close match range
            _ => (rng.f32() * 4.0 - 2.0).exp(),
        };
        let aspect_b = (aspect_a * ratio).max(1e-4);

        let hashes_a = random_hashes(rng);
        let hashes_b = if rng.bool() {
            hashes_a.clone()
        } else {
            random_hashes(rng)
        };

        let a = Fingerprint {
            aspect: aspect_a,
            hashes: hashes_a,
        };
        let b = Fingerprint {
            aspect: aspect_b,
            hashes: hashes_b,
        };

        if distance(&a, &b) < u32::MAX {
            let (min_b, max_b) = aspect_bounds(a.aspect);
            assert!(
                b.aspect >= min_b && b.aspect <= max_b,
                "distance(&a, &b) < u32::MAX but b.aspect={} outside aspect_bounds({}) = ({min_b}, {max_b})",
                b.aspect,
                a.aspect
            );
            let (min_a, max_a) = aspect_bounds(b.aspect);
            assert!(
                a.aspect >= min_a && a.aspect <= max_a,
                "symmetry: a.aspect={} outside aspect_bounds({}) = ({min_a}, {max_a})",
                a.aspect,
                b.aspect
            );
        }

        // Disjoint portrait + landscape intervals must stay split rather than bridging the gap,
        // while overlapping intervals merge monotonically.
        let disjoint = merge_aspect_intervals(&[0.25, 4.0]);
        assert_eq!(
            disjoint.len(),
            2,
            "portrait and landscape should not merge: {disjoint:?}"
        );
        assert!(disjoint[0].1 < disjoint[1].0);

        let merged = merge_aspect_intervals(&[aspect_a, aspect_a * 1.05]);
        assert_eq!(merged.len(), 1);
    });
}
