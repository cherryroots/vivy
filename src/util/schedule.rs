//! The shared natural-language schedule grammar, written with the `winnow` parser-combinator crate.
//!
//! Used by both `reminders` and `routines`. Everything here is pure: text goes in, a time comes
//! out. Nothing touches Discord or the database, so the tests at the bottom run without either.
//!
//! The grammar is built from small parsers that each understand one thing (`duration`,
//! `clock`, `day`, `zone`) and are combined into `when`. Each small parser is a plain
//! function `fn(&mut &str) -> ModalResult<T>`: it reads from the front of the input, moves
//! the input forward past what it read, and returns what it found.

use chrono::{
    DateTime, Datelike, Days, Months, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc, Weekday,
};
use chrono_tz::Tz;
use winnow::ModalResult;
use winnow::ascii::{Caseless, dec_uint, space0, space1};
use winnow::combinator::{alt, cut_err, fail, not, opt, peek, preceded, repeat, terminated};
use winnow::error::{ContextError, ErrMode, StrContext, StrContextValue};
use winnow::prelude::*;
use winnow::token::{literal, one_of, take_while};

/// A time expression as the user wrote it. [`resolve`] turns it into an actual instant.
#[derive(Debug, Clone, PartialEq)]
pub enum When {
    /// "in 2h30m", "in 1 week and 2 days"
    In(Vec<(u32, Unit)>),
    /// "at 16:30 CET", "tomorrow at 3pm", "next friday", "on 2026-12-24 at noon"
    At {
        day: Option<Day>,
        time: Option<NaiveTime>,
        zone: Option<Tz>,
    },
    /// "every day at 9:00", "every weekday at 8:30 CET", "every monday", "every 2 hours"
    Every(Repeat),
}

/// How a recurring reminder repeats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Repeat {
    pub rule: Rule,
    /// The clock time of a day rule ("every monday at 9:30"); 09:00 when not given.
    pub time: Option<NaiveTime>,
    /// The zone the clock time and calendar days are in; the user's own when not given.
    pub zone: Option<Tz>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rule {
    /// "every day"
    Daily,
    /// "every weekday": Monday to Friday.
    Weekdays,
    /// "every monday"
    Weekly(Weekday),
    /// "every month on the 1st": day 1..=31 of each month that has that day.
    Monthly(u32),
    /// "every 2 hours", "every week": this long after the last one. Hours or longer.
    Interval(u32, Unit),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unit {
    Year,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Day {
    Today,
    Tomorrow,
    /// "next week": seven days from today.
    NextWeek,
    /// `next: true` for "next friday", which never means today.
    Weekday {
        day: Weekday,
        next: bool,
    },
    Date(NaiveDate),
    /// "on the 15th": the next 15th, this month or next.
    Monthly(u32),
    /// "march 3", "3rd of march", "24.12": the next such date, this year or next.
    Yearly {
        month: u32,
        day: u32,
    },
}

/// A reminder message split into its time and its text.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub when: When,
    pub message: String,
}

/// Splits "in 2h check the oven" or "check the oven in 2h" into a time and a message.
///
/// The time is looked for at the start first, then at the end. On failure the error is a
/// sentence that can be shown to the user as is.
pub fn parse_reminder(text: &str) -> Result<Parsed, String> {
    let text = text.trim();

    // 1. The time comes first: "in 2h check the oven".
    let mut input = text;
    let leading_error = match when.parse_next(&mut input) {
        Ok(when) => {
            let parsed = day_then_time(when, input);
            // "in 2 weeks on friday …", "every monday and wednesday …": the rest of the
            // schedule would silently become the message. Better to say so and let chat
            // sort it out.
            if let Some(more) = more_schedule(&parsed.message) {
                return Err(format!(
                    "That has more than one time in it (\"{more}\"). Which one do you mean?"
                ));
            }
            return Ok(parsed);
        }
        Err(err) => (text.len() - input.len(), err),
    };

    // 2. The time comes last: "check the oven in 2h".
    if let Some((start, when)) = time_at_end(text) {
        return Ok(Parsed {
            when,
            message: clean_message(&text[..start]),
        });
    }

    // 3. Neither worked. If the start looked like a time ("in ...", "at ..."), say where it
    //    went wrong; otherwise there was no time at all.
    let (offset, err) = leading_error;
    match err {
        ErrMode::Cut(err) => {
            let word = text[offset..]
                .split_whitespace()
                .next()
                .unwrap_or("the end");
            Err(format!(
                "I got stuck at \"{word}\": I expected {}.",
                expected(&err)
            ))
        }
        _ => Err("I couldn't find a time in that.".to_string()),
    }
}

/// The time was at the start and `rest` is the message after it. For "tomorrow call mom at
/// 5pm" the start only gave a day, so the time at the end of `rest` is used with it; for
/// "at 5pm call mom tomorrow" the start only gave a time, so the day at the end is.
fn day_then_time(when: When, rest: &str) -> Parsed {
    if let When::At {
        day: Some(day),
        time: None,
        ..
    } = when
        && let Some((
            start,
            When::At {
                day: None,
                time,
                zone,
            },
        )) = time_at_end(rest)
    {
        return Parsed {
            when: When::At {
                day: Some(day),
                time,
                zone,
            },
            message: clean_message(&rest[..start]),
        };
    }
    if let When::At {
        day: None,
        time: Some(time),
        zone,
    } = when
        && let Some((start, day)) = day_at_end(rest)
    {
        return Parsed {
            when: When::At {
                day: Some(day),
                time: Some(time),
                zone,
            },
            message: clean_message(&rest[..start]),
        };
    }
    Parsed {
        when,
        message: clean_message(rest),
    }
}

/// A day on its own at the end of `text` ("call mom tomorrow"): where it starts, and the day.
fn day_at_end(text: &str) -> Option<(usize, Day)> {
    for start in word_starts(text) {
        let mut tail = &text[start..];
        if let Ok(day) = day.parse_next(&mut tail)
            && tail.trim_end_matches(['.', '!', '?', ' ']).is_empty()
        {
            return Some((start, day));
        }
    }
    None
}

/// The schedule words at the start of a message that should have been part of the time:
/// "on friday …", "and wednesday …", "evening …". Returns them for the error message.
fn more_schedule(message: &str) -> Option<&str> {
    let mut input = message;
    let found = alt((
        (word("on"), space1, day).take(),
        (word("and"), space1, weekday).take(),
        (opt(in_the), day_part).take(),
    ))
    .parse_next(&mut input)
    .ok()?;
    Some(found.trim_end())
}

/// Where each word after the first starts.
fn word_starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.char_indices()
        .filter(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
}

/// Finds a time at the end of `text`: tries every word as the start of the time, from the
/// left, and takes the first one that reads all the way to the end. Returns where the time
/// starts and the time.
fn time_at_end(text: &str) -> Option<(usize, When)> {
    for start in word_starts(text) {
        let mut tail = &text[start..];
        if let Ok(when) = when.parse_next(&mut tail)
            && tail.trim_end_matches(['.', '!', '?', ' ']).is_empty()
        {
            return Some((start, when));
        }
    }
    None
}

/// Reads a time on its own, like "in 2h" or "tomorrow at 9am". Used by the chat tool, where
/// the model passes the time and the message separately.
pub fn parse_when(text: &str) -> Result<When, String> {
    parse_when_inner(text, false)
}

/// Like [`parse_when`], but also accepts minute-level repeat intervals (such as "every 30
/// minutes") so callers like `routines` can enforce their own configurable minimum interval
/// with [`check_min_interval`].
pub fn parse_when_with_minutes(text: &str) -> Result<When, String> {
    parse_when_inner(text, true)
}

fn parse_when_inner(text: &str, allow_minutes: bool) -> Result<When, String> {
    let mut input = text.trim();
    let parsed = if allow_minutes {
        when_with_minutes.parse_next(&mut input)
    } else {
        when.parse_next(&mut input)
    };
    match parsed {
        Ok(when) if input.trim_end_matches(['.', '!', '?', ' ']).is_empty() => Ok(when),
        Ok(_) => Err(format!(
            "I didn't understand \"{}\" after the time.",
            input.trim()
        )),
        Err(ErrMode::Cut(err)) => Err(format!("I expected {}.", expected(&err))),
        Err(_) => Err("That isn't a time I understand.".to_string()),
    }
}

/// Minimum interval between consecutive occurrences of `repeat`, in minutes.
pub fn repeat_interval_minutes(repeat: &Repeat) -> u64 {
    match repeat.rule {
        Rule::Daily | Rule::Weekdays => 24 * 60,
        Rule::Weekly(_) => 7 * 24 * 60,
        Rule::Monthly(_) => 28 * 24 * 60,
        Rule::Interval(n, unit) => {
            let n = u64::from(n);
            match unit {
                Unit::Second => 0,
                Unit::Minute => n,
                Unit::Hour => n.saturating_mul(60),
                Unit::Day => n.saturating_mul(24 * 60),
                Unit::Week => n.saturating_mul(7 * 24 * 60),
                Unit::Month => n.saturating_mul(28 * 24 * 60),
                Unit::Year => n.saturating_mul(365 * 24 * 60),
            }
        }
    }
}

/// Rejects recurring rules that fire more often than `min_minutes`.
pub fn check_min_interval(repeat: &Repeat, min_minutes: u64) -> Result<(), String> {
    if min_minutes == 0 {
        return Ok(());
    }
    let minutes = repeat_interval_minutes(repeat);
    if minutes < min_minutes {
        return Err(format!(
            "That repeats too often (every {minutes} minutes). The minimum interval is {min_minutes} minutes."
        ));
    }
    Ok(())
}

/// Turns a parsed time into an instant. `now` is the current time and `home` is the
/// user's timezone, used when the text doesn't name one.
pub fn resolve(when: &When, now: DateTime<Utc>, home: Tz) -> Result<DateTime<Utc>, String> {
    let too_far = || "That's too far in the future.".to_string();
    match when {
        When::Every(repeat) => next_repeat(repeat, now, home),
        When::In(parts) => {
            let mut t = now;
            for &(n, unit) in parts {
                t = add(t, n, unit, home).ok_or_else(too_far)?;
            }
            if t <= now {
                return Err("That duration is zero.".to_string());
            }
            Ok(t)
        }
        When::At { day, time, zone } => {
            let zone = zone.unwrap_or(home);
            let today = now.with_timezone(&zone).date_naive();
            let time = time.unwrap_or(NINE_AM);
            let date = match day {
                // "at 15:00": today, or tomorrow if 15:00 has already passed.
                None => {
                    let t = to_utc(zone, today, time)?;
                    if t > now {
                        return Ok(t);
                    }
                    today.succ_opt().ok_or_else(too_far)?
                }
                Some(Day::Today) => today,
                Some(Day::Tomorrow) => today.succ_opt().ok_or_else(too_far)?,
                Some(Day::NextWeek) => today + Days::new(7),
                // The next Nth: the earliest month that has day N and whose time is still ahead.
                Some(Day::Monthly(day)) => {
                    let first_of_month = today.with_day(1).ok_or_else(too_far)?;
                    let found = (0..=12).find_map(|months| {
                        let date = first_of_month
                            .checked_add_months(Months::new(months))?
                            .with_day(*day)?;
                        if date > today
                            || (date == today && to_utc(zone, date, time).is_ok_and(|t| t > now))
                        {
                            Some(date)
                        } else {
                            None
                        }
                    });
                    match found {
                        Some(date) => date,
                        None => return Err(format!("No month has a day {day}.")),
                    }
                }
                // The next March 3 (or Feb 29 in the next leap year; up to 8 years across a
                // non-leap century like 2100).
                Some(Day::Yearly { month, day }) => {
                    let found = (0..=8).find_map(|years| {
                        let date = NaiveDate::from_ymd_opt(today.year() + years, *month, *day)?;
                        if date > today
                            || (date == today && to_utc(zone, date, time).is_ok_and(|t| t > now))
                        {
                            Some(date)
                        } else {
                            None
                        }
                    });
                    match found {
                        Some(date) => date,
                        None => return Err(format!("There's no day {day} in that month.")),
                    }
                }
                Some(Day::Weekday { day, next }) => {
                    let ahead = (7 + day.num_days_from_monday()
                        - today.weekday().num_days_from_monday())
                        % 7;
                    let date = today + Days::new(ahead.into());
                    // "friday" on a Friday means today if the time is still ahead.
                    // "next friday" on a Friday means a week from now.
                    if ahead == 0 && (*next || to_utc(zone, date, time)? <= now) {
                        date + Days::new(7)
                    } else {
                        date
                    }
                }
                Some(Day::Date(date)) => *date,
            };
            let t = to_utc(zone, date, time)?;
            if t <= now {
                return Err(format!("<t:{}:f> has already passed.", t.timestamp()));
            }
            Ok(t)
        }
    }
}

/// The first time `repeat` comes up after `after`. `home` is the user's timezone, used
/// when the repeat doesn't name one.
pub fn next_repeat(
    repeat: &Repeat,
    after: DateTime<Utc>,
    home: Tz,
) -> Result<DateTime<Utc>, String> {
    let zone = repeat.zone.unwrap_or(home);
    let too_far = || "That's too far in the future.".to_string();
    let wanted = |day: Weekday| match repeat.rule {
        Rule::Daily => true,
        Rule::Weekdays => day.num_days_from_monday() < 5,
        Rule::Weekly(weekday) => day == weekday,
        Rule::Monthly(_) | Rule::Interval(..) => false,
    };
    if let Rule::Interval(n, unit) = repeat.rule {
        return add(after, n, unit, zone).ok_or_else(too_far);
    }
    if let Rule::Monthly(day) = repeat.rule {
        let time = repeat.time.unwrap_or(NINE_AM);
        let first = after.with_timezone(&zone).date_naive();
        let first_of_month = first.with_day(1).ok_or_else(too_far)?;
        for months in 0..=12 {
            let Some(date) = first_of_month
                .checked_add_months(Months::new(months))
                .and_then(|d| d.with_day(day))
            else {
                continue;
            };
            if date < first {
                continue;
            }
            let t = to_utc(zone, date, time)?;
            if t > after {
                return Ok(t);
            }
        }
        return Err(format!("No month has a day {day}."));
    }
    // A day rule: the first wanted day, from the day of `after`, whose time is still ahead.
    // Eight days always hold one.
    let time = repeat.time.unwrap_or(NINE_AM);
    let first = after.with_timezone(&zone).date_naive();
    for ahead in 0..8 {
        let Some(date) = first.checked_add_days(Days::new(ahead)) else {
            return Err(too_far());
        };
        if wanted(date.weekday()) {
            let t = to_utc(zone, date, time)?;
            if t > after {
                return Ok(t);
            }
        }
    }
    Err(too_far())
}

/// The next time `repeat` comes up after `after`, anchored at `scheduled` for interval
/// rules so late deliveries don't drift the schedule.
pub fn next_repeat_after(
    repeat: &Repeat,
    scheduled: DateTime<Utc>,
    after: DateTime<Utc>,
    home: Tz,
) -> Result<DateTime<Utc>, String> {
    let target = scheduled.max(after);
    let Rule::Interval(n, unit) = repeat.rule else {
        return next_repeat(repeat, target, home);
    };
    if n == 0 {
        return Err("Repeat interval must be at least 1.".to_string());
    }
    let zone = repeat.zone.unwrap_or(home);
    let too_far = || "That's too far in the future.".to_string();
    if matches!(unit, Unit::Hour | Unit::Minute) {
        let unit_secs = if unit == Unit::Hour { 3600 } else { 60 };
        let step = i64::from(n).checked_mul(unit_secs).ok_or_else(too_far)?;
        let diff = target
            .timestamp()
            .checked_sub(scheduled.timestamp())
            .ok_or_else(too_far)?;
        let k = (diff / step).checked_add(1).ok_or_else(too_far)?;
        let next = scheduled
            .timestamp()
            .checked_add(k.checked_mul(step).ok_or_else(too_far)?)
            .ok_or_else(too_far)?;
        return DateTime::from_timestamp(next, 0).ok_or_else(too_far);
    }
    // Step by multiples of `n` from `scheduled` so calendar intervals don't drift.
    for step in 1_u32.. {
        let total = n.checked_mul(step).ok_or_else(too_far)?;
        let candidate = add(scheduled, total, unit, zone).ok_or_else(too_far)?;
        if candidate > target {
            return Ok(candidate);
        }
    }
    Err(too_far())
}

/// How a repeat is saved and shown: "every monday at 09:00 Europe/Oslo", "every 2 hours".
/// The zone (`home` when the repeat named none) is written out, so later changes to the
/// user's timezone don't move it, and [`parse_repeat`] reads it back.
pub fn describe_repeat(repeat: &Repeat, home: Tz) -> String {
    let zone = repeat.zone.unwrap_or(home);
    let time = repeat.time.unwrap_or(NINE_AM).format("%-H:%M");
    let days = match repeat.rule {
        Rule::Daily => "day".to_string(),
        Rule::Weekdays => "weekday".to_string(),
        Rule::Weekly(day) => weekday_name(day).to_string(),
        Rule::Monthly(day) => format!("month on the {}", format_ordinal(day)),
        Rule::Interval(n, unit) => {
            let name = match unit {
                Unit::Year => "year",
                Unit::Month => "month",
                Unit::Week => "week",
                Unit::Day => "day",
                Unit::Hour | Unit::Second => "hour",
                Unit::Minute => "minute",
            };
            let every = match (n, unit) {
                // "every day" parses as Rule::Daily (09:00), so keep the "1" for an interval.
                (1, Unit::Day) => "every 1 day".to_string(),
                (1, _) => format!("every {name}"),
                (n, _) => format!("every {n} {name}s"),
            };
            // Hours are exact; days and longer follow the calendar in the zone.
            return match unit {
                Unit::Hour | Unit::Minute | Unit::Second => every,
                _ => format!("{every} {zone}"),
            };
        }
    };
    format!("every {days} at {time} {zone}")
}

/// Reads a repeat saved by [`describe_repeat`].
pub fn parse_repeat(text: &str) -> Option<Repeat> {
    match parse_when_with_minutes(text) {
        Ok(When::Every(repeat)) => Some(repeat),
        _ => None,
    }
}

fn format_ordinal(day: u32) -> String {
    let suffix = match (day % 10, day % 100) {
        (1, n) if n != 11 => "st",
        (2, n) if n != 12 => "nd",
        (3, n) if n != 13 => "rd",
        _ => "th",
    };
    format!("{day}{suffix}")
}

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
}

/// Looks up a timezone by IANA name ("Europe/Oslo") or a common abbreviation ("CET").
///
/// Abbreviations map to a real place, so summer time is handled: "CET" in July is UTC+2.
/// Single words that aren't abbreviations are rejected on purpose, because tz names like
/// "Turkey" or "Japan" are also ordinary words in a reminder.
pub fn lookup_zone(name: &str) -> Option<Tz> {
    // Two letters are only a zone in capitals, so "at 5pm et voilà" stays in the user's own
    // zone while "5pm ET" means New York.
    if name.len() == 2 && name != name.to_ascii_uppercase() {
        return None;
    }
    let zone = match name.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "Z" => Tz::UTC,
        "EST" | "EDT" | "ET" => Tz::America__New_York,
        "CST" | "CDT" | "CT" => Tz::America__Chicago,
        "MST" | "MDT" | "MT" => Tz::America__Denver,
        "PST" | "PDT" | "PT" => Tz::America__Los_Angeles,
        "AKST" | "AKDT" => Tz::America__Anchorage,
        "HST" => Tz::Pacific__Honolulu,
        "WET" | "WEST" => Tz::Europe__Lisbon,
        "CET" | "CEST" => Tz::Europe__Paris,
        "EET" | "EEST" => Tz::Europe__Helsinki,
        "BST" => Tz::Europe__London,
        "MSK" => Tz::Europe__Moscow,
        "SAST" => Tz::Africa__Johannesburg,
        "HKT" => Tz::Asia__Hong_Kong,
        "SGT" => Tz::Asia__Singapore,
        "JST" => Tz::Asia__Tokyo,
        "KST" => Tz::Asia__Seoul,
        "AEST" | "AEDT" => Tz::Australia__Sydney,
        "NZST" | "NZDT" => Tz::Pacific__Auckland,
        _ if name.contains('/') => return Tz::from_str_insensitive(name).ok(),
        _ => return None,
    };
    Some(zone)
}

/// The abbreviations [`lookup_zone`] knows, for `/timezone`'s suggestions.
pub const ZONE_ABBREVIATIONS: &[&str] = &[
    "UTC", "GMT", "ET", "EST", "EDT", "CT", "CST", "CDT", "MT", "MST", "MDT", "PT", "PST", "PDT",
    "AKST", "HST", "WET", "CET", "CEST", "EET", "BST", "MSK", "SAST", "HKT", "SGT", "JST", "KST",
    "AEST", "AEDT", "NZST",
];

/// How a saved repeat reads to a person: "every day at 9:00", with the zone only when it
/// isn't the viewer's own ("every day at 9:00 in Europe/Oslo").
pub fn repeat_for_display(saved: &str, viewer: Tz) -> String {
    let Some(repeat) = parse_repeat(saved) else {
        return saved.to_string();
    };
    let zone = repeat.zone.unwrap_or(viewer);
    let full = describe_repeat(&repeat, viewer);
    // `describe_repeat` ends with the zone (except for hourly repeats): take it off.
    let plain = full
        .strip_suffix(zone.name())
        .map_or(full.as_str(), str::trim_end);
    if zone == viewer {
        plain.to_string()
    } else {
        format!("{plain} in {}", zone.name())
    }
}

// ---------------------------------------------------------------------------------------
// The grammar
// ---------------------------------------------------------------------------------------

const NINE_AM: NaiveTime = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
/// "tonight", "night": 20:00.
const EVENING_LATE: NaiveTime = NaiveTime::from_hms_opt(20, 0, 0).unwrap();

/// The whole time expression.
fn when(input: &mut &str) -> ModalResult<When> {
    alt((
        in_duration,
        at_time,
        every,
        shorthand_repeat,
        tonight,
        on_day,
    ))
    .parse_next(input)
}

/// Like [`when`], allowing minute-level repeat intervals in `every`.
fn when_with_minutes(input: &mut &str) -> ModalResult<When> {
    alt((
        in_duration,
        at_time,
        every_with_minutes,
        shorthand_repeat,
        tonight,
        on_day,
    ))
    .parse_next(input)
}

/// "daily", "daily at 9:00", "weekly", "monthly", "monthly on the 1st at 9:00", "hourly".
fn shorthand_repeat(input: &mut &str) -> ModalResult<When> {
    let rule = alt((
        word("daily").value(Rule::Daily),
        word("weekly").value(Rule::Interval(1, Unit::Week)),
        (word("monthly"), space1, monthly_day_clause).map(|(_, _, day)| Rule::Monthly(day)),
        word("monthly").value(Rule::Interval(1, Unit::Month)),
        word("hourly").value(Rule::Interval(1, Unit::Hour)),
    ))
    .parse_next(input)?;
    let time = day_clock.parse_next(input)?;
    if time.is_some() && !matches!(rule, Rule::Daily | Rule::Monthly(_)) {
        return refuse(input, interval_clock_hint(rule));
    }
    let zone = opt(preceded(space1, zone)).parse_next(input)?;
    Ok(When::Every(Repeat { rule, time, zone }))
}

/// Hint shown when a clock time is attached to an interval repeat that has no calendar day.
fn interval_clock_hint(rule: Rule) -> &'static str {
    match rule {
        Rule::Interval(_, Unit::Month) => {
            "a day of the month for that time, like every month on the 1st at 9:00"
        }
        _ => "a repeat with a day for that time, like every monday at 10:00",
    }
}

/// "on the 1st", "on 15th", "the 1st"
fn monthly_day_clause(input: &mut &str) -> ModalResult<u32> {
    let day = preceded(
        (opt((word("on"), space1)), opt((word("the"), space1))),
        ordinal_only,
    )
    .parse_next(input)?;
    if peek((
        space1,
        alt((
            weekday.void(),
            any_word(&["weekdays", "weekday", "weekends", "weekend"]).void(),
            (opt((word("of"), space1)), month_name).void(),
        )),
    ))
    .parse_next(input)
    .is_ok()
    {
        return refuse(
            input,
            "a day of the month like every month on the 1st at 9:00",
        );
    }
    Ok(day)
}

/// "tonight": today at 20:00.
fn tonight(input: &mut &str) -> ModalResult<When> {
    word("tonight").parse_next(input)?;
    let zone = opt(preceded(space1, zone)).parse_next(input)?;
    Ok(When::At {
        day: Some(Day::Today),
        time: Some(EVENING_LATE),
        zone,
    })
}

/// Stop parsing with a hint. Used where a phrase is understood well enough to know it
/// can't be done, so the user gets a reason instead of a generic "couldn't read that".
fn refuse<T>(input: &mut &str, hint: &'static str) -> ModalResult<T> {
    cut_err(fail).context(describe(hint)).parse_next(input)
}

/// "every day at 9:00", "every weekday 8:30 CET", "every monday", "every 2 hours",
/// "every 3 days Europe/Oslo"
fn every(input: &mut &str) -> ModalResult<When> {
    every_inner(input, false)
}

fn every_with_minutes(input: &mut &str) -> ModalResult<When> {
    every_inner(input, true)
}

fn every_inner(input: &mut &str, allow_minutes: bool) -> ModalResult<When> {
    (word("every"), space1).parse_next(input)?;
    // "every other monday" would need a rule the scheduler doesn't have (a weekday every
    // second week), so it's refused with a hint rather than read as every Monday.
    if peek((word("other"), space1, weekday))
        .parse_next(input)
        .is_ok()
    {
        return refuse(
            input,
            "a repeat I can do: every other week works, every other monday doesn't yet",
        );
    }
    let interval_parser = if allow_minutes {
        repeat_interval_with_minutes
    } else {
        repeat_interval
    };
    let (rule, time) = cut_err(alt((
        (repeat_days, day_clock),
        (interval_parser, day_clock),
    )))
    .context(describe(
        "a repeat like every day at 9:00, every monday or every 2 hours",
    ))
    .parse_next(input)?;
    if time.is_some() && matches!(rule, Rule::Interval(..)) {
        return refuse(input, interval_clock_hint(rule));
    }
    // "every monday and wednesday": one weekday per reminder, so say so.
    if peek((space1, word("and"), space1, weekday))
        .parse_next(input)
        .is_ok()
    {
        return refuse(
            input,
            "one weekday per repeat: set a second reminder for the other day",
        );
    }
    let zone = opt(preceded(space1, zone)).parse_next(input)?;
    Ok(When::Every(Repeat { rule, time, zone }))
}

/// "day", "weekday", "weekend" (Saturday), "monday", "month on the 1st", "1st of the month"
fn repeat_days(input: &mut &str) -> ModalResult<Rule> {
    alt((
        word("day").value(Rule::Daily),
        any_word(&["weekdays", "weekday"]).value(Rule::Weekdays),
        any_word(&["weekends", "weekend"]).value(Rule::Weekly(Weekday::Sat)),
        (word("month"), space1, monthly_day_clause).map(|(_, _, day)| Rule::Monthly(day)),
        monthly_ordinal,
        weekday.map(Rule::Weekly),
    ))
    .parse_next(input)
}

/// "1st of the month", "15th of month", or bare "1st" (as long as it isn't followed by a
/// weekday, time unit, or month name like "every 2nd tuesday", "every 2nd week", or
/// "every 1st of april").
fn monthly_ordinal(input: &mut &str) -> ModalResult<Rule> {
    let day = ordinal_only.parse_next(input)?;
    let explicit_month = opt((
        space1,
        word("of"),
        space1,
        opt((word("the"), space1)),
        word("month"),
    ))
    .parse_next(input)?
    .is_some();
    if !explicit_month
        && peek((
            space1,
            alt((
                weekday.void(),
                any_word(&["weekdays", "weekday", "weekends", "weekend"]).void(),
                unit.void(),
                (opt((word("of"), space1)), month_name).void(),
                (word("of"), space1, opt((word("the"), space1)), unit).void(),
            )),
        ))
        .parse_next(input)
        .is_ok()
    {
        return backtrack();
    }
    Ok(Rule::Monthly(day))
}

/// The optional clock after a day or a repeat: " at 9:30", " 9:30", " morning". A bare
/// hour ("tomorrow at 7") is an error rather than nothing, so "7" isn't silently 09:00 with
/// "at 7" left in the message.
fn day_clock(input: &mut &str) -> ModalResult<Option<NaiveTime>> {
    let time = opt(preceded(
        space1,
        alt((
            preceded(opt((word("at"), space1)), clock),
            preceded(opt(in_the), day_part),
        )),
    ))
    .parse_next(input)?;
    if time.is_none()
        && peek((
            space1,
            word("at"),
            space1,
            take_while(1..=2, |c: char| c.is_ascii_digit()),
        ))
        .parse_next(input)
        .is_ok()
    {
        return refuse(
            input,
            "a clock time with minutes or am/pm, like 7:00 or 7pm",
        );
    }
    Ok(time)
}

/// "in the " before a part of the day: "tomorrow in the evening".
fn in_the(input: &mut &str) -> ModalResult<()> {
    (word("in"), space1, word("the"), space1)
        .void()
        .parse_next(input)
}

/// "morning" (09:00), "afternoon" (14:00), "evening" (18:00), "night" (20:00).
fn day_part(input: &mut &str) -> ModalResult<NaiveTime> {
    alt((
        word("morning").value(NINE_AM),
        word("afternoon").value(NaiveTime::from_hms_opt(14, 0, 0).unwrap()),
        word("evening").value(NaiveTime::from_hms_opt(18, 0, 0).unwrap()),
        word("night").value(EVENING_LATE),
    ))
    .parse_next(input)
}

/// "2 hours", "hour", "3 days", "week", "other week" (2 weeks). Minutes and seconds are
/// refused: a reminder every few minutes would only be noise.
fn repeat_interval(input: &mut &str) -> ModalResult<Rule> {
    repeat_interval_inner(input, false)
}

fn repeat_interval_with_minutes(input: &mut &str) -> ModalResult<Rule> {
    repeat_interval_inner(input, true)
}

fn repeat_interval_inner(input: &mut &str, allow_minutes: bool) -> ModalResult<Rule> {
    let n: Option<u32> =
        opt(terminated(alt((dec_uint, word("other").value(2))), space0)).parse_next(input)?;
    let unit = unit.parse_next(input)?;
    match (n.unwrap_or(1), unit) {
        (0, _) | (_, Unit::Second) => backtrack(),
        (_, Unit::Minute) if !allow_minutes => backtrack(),
        (n, unit) => Ok(Rule::Interval(n, unit)),
    }
}

/// "in 2h30m", "in 1 week and 2 days"
fn in_duration(input: &mut &str) -> ModalResult<When> {
    (word("in"), space1).parse_next(input)?;
    // After "in" there must be a duration. `cut_err` stops `alt` from trying the other
    // forms, so the error points at the word that isn't a duration.
    let parts = cut_err(duration)
        .context(describe("a duration like 2h30m or 3 days"))
        .parse_next(input)?;
    Ok(When::In(parts))
}

/// "at 16:30", "at 3pm CET", "at 2026-03-01 15:04 EST", "at 9:00 tomorrow"
fn at_time(input: &mut &str) -> ModalResult<When> {
    (word("at"), space1).parse_next(input)?;
    let (date, time) = cut_err(alt((
        (date, space1, opt((word("at"), space1)), clock).map(|(d, _, _, t)| (Some(d), t)),
        clock.map(|t| (None, t)),
    )))
    .context(describe("a time like 16:30, 3pm or noon"))
    .parse_next(input)?;
    let zone = opt(preceded(space1, zone)).parse_next(input)?;
    let day = match date {
        Some(date) => Some(Day::Date(date)),
        None => opt(preceded(space1, day)).parse_next(input)?,
    };
    Ok(When::At {
        day,
        time: Some(time),
        zone,
    })
}

/// "tomorrow", "friday at 3pm", "next friday 9:30 CET", "on 2026-12-24 at noon"
fn on_day(input: &mut &str) -> ModalResult<When> {
    let day = day.parse_next(input)?;
    let time = day_clock.parse_next(input)?;
    let zone = match time {
        Some(_) => opt(preceded(space1, zone)).parse_next(input)?,
        None => None,
    };
    Ok(When::At {
        day: Some(day),
        time,
        zone,
    })
}

/// One or more "<number> <unit>" parts, optionally separated by spaces, commas or "and".
fn duration(input: &mut &str) -> ModalResult<Vec<(u32, Unit)>> {
    let separator = (space0, opt((alt((",", word("and"))), space0)));
    let parts: Vec<Vec<(u32, Unit)>> =
        repeat(1.., preceded(separator, duration_part)).parse_next(input)?;
    let parts: Vec<(u32, Unit)> = parts.into_iter().flatten().collect();
    if parts.iter().all(|&(n, _)| n == 0) {
        return backtrack();
    }
    Ok(parts)
}

/// "2h", "30 minutes", "an hour", "half an hour", "1.5 hours", "1h30", "an hour and a half".
/// Fractions become the next smaller unit, so the parts stay whole numbers.
fn duration_part(input: &mut &str) -> ModalResult<Vec<(u32, Unit)>> {
    // "half an hour", "half a day"
    // `opt` puts the input back where it was when the words aren't there.
    if opt((word("half"), space1, any_word(&["an", "a"]), space1))
        .parse_next(input)?
        .is_some()
    {
        let unit = unit.parse_next(input)?;
        return halve(unit).map(|part| vec![part]);
    }
    let n: u32 = alt((dec_uint, any_word(&["an", "a"]).value(1))).parse_next(input)?;
    let tenths: Option<u32> = opt(preceded(
        '.',
        take_while(1, |c: char| c.is_ascii_digit()).parse_to(),
    ))
    .parse_next(input)?;
    space0.parse_next(input)?;
    let unit = unit.parse_next(input)?;
    let mut parts = vec![(n, unit)];
    if let Some(tenths) = tenths.filter(|&t| t > 0) {
        let (per, smaller) = smaller_unit(unit)?;
        parts.push((per * tenths / 10, smaller));
    }
    // "1h30": minutes glued to the hours.
    if unit == Unit::Hour
        && let Some(minutes) = opt(terminated(
            two_digits,
            not(one_of(|c: char| c.is_alphanumeric() || c == ':')),
        ))
        .parse_next(input)?
    {
        parts.push((minutes, Unit::Minute));
    }
    // "an hour and a half"
    if opt((space1, word("and"), space1, word("a"), space1, word("half")))
        .parse_next(input)?
        .is_some()
    {
        parts.push(halve(unit)?);
    }
    Ok(parts)
}

/// How many of the next smaller unit make one of `unit`: an hour is 60 minutes.
fn smaller_unit(unit: Unit) -> ModalResult<(u32, Unit)> {
    Ok(match unit {
        Unit::Week => (7, Unit::Day),
        Unit::Day => (24, Unit::Hour),
        Unit::Hour => (60, Unit::Minute),
        Unit::Minute => (60, Unit::Second),
        _ => return backtrack(),
    })
}

/// Half of `unit` in the next smaller one: half an hour is 30 minutes.
fn halve(unit: Unit) -> ModalResult<(u32, Unit)> {
    let (per, smaller) = smaller_unit(unit)?;
    Ok((per / 2, smaller))
}

fn unit(input: &mut &str) -> ModalResult<Unit> {
    // Longer spellings come first, so "mins" isn't read as "m" followed by "ins".
    alt((
        any_word(&["years", "year", "yrs", "yr", "y"]).value(Unit::Year),
        any_word(&["months", "month", "mos", "mo"]).value(Unit::Month),
        any_word(&["weeks", "week", "wks", "wk", "w"]).value(Unit::Week),
        any_word(&["days", "day", "d"]).value(Unit::Day),
        any_word(&["hours", "hour", "hrs", "hr", "h"]).value(Unit::Hour),
        any_word(&["minutes", "minute", "mins", "min", "m"]).value(Unit::Minute),
        any_word(&["seconds", "second", "secs", "sec", "s"]).value(Unit::Second),
    ))
    .parse_next(input)
}

/// "16:30", "16:30:15", "3pm", "3:30 pm", "noon", "midnight"
fn clock(input: &mut &str) -> ModalResult<NaiveTime> {
    alt((
        word("noon").value(NaiveTime::from_hms_opt(12, 0, 0).unwrap()),
        word("midnight").value(NaiveTime::MIN),
        numeric_clock,
    ))
    .parse_next(input)
}

fn numeric_clock(input: &mut &str) -> ModalResult<NaiveTime> {
    // One or two digits, so "08:30" works too (`dec_uint` stops after a leading 0).
    let hour: u32 = take_while(1..=2, |c: char| c.is_ascii_digit())
        .parse_to()
        .parse_next(input)?;
    let minute = opt(preceded(':', two_digits)).parse_next(input)?;
    let second = match minute {
        Some(_) => opt(preceded(':', two_digits)).parse_next(input)?,
        None => None,
    };
    let pm = opt(preceded(space0, any_word(&["am", "pm"])))
        .map(|m| m.map(|m: &str| m.eq_ignore_ascii_case("pm")))
        .parse_next(input)?;

    // A bare number like "at 5" is too vague: it needs minutes or am/pm.
    if minute.is_none() && pm.is_none() {
        return backtrack();
    }
    let hour = match pm {
        None => hour,
        Some(_) if !(1..=12).contains(&hour) => return backtrack(),
        Some(true) => hour % 12 + 12,
        Some(false) => hour % 12,
    };
    match NaiveTime::from_hms_opt(hour, minute.unwrap_or(0), second.unwrap_or(0)) {
        Some(time) => {
            token_end.parse_next(input)?;
            Ok(time)
        }
        None => backtrack(),
    }
}

/// "today", "tomorrow", "friday", "this friday", "next friday", "next week", "on friday",
/// "2026-12-24", "on 2026-12-24", "on the 15th", "on march 3", "3rd of march", "24.12"
fn day(input: &mut &str) -> ModalResult<Day> {
    alt((
        word("today").value(Day::Today),
        word("tomorrow").value(Day::Tomorrow),
        (word("next"), space1, word("week")).value(Day::NextWeek),
        preceded((word("next"), space1), weekday).map(|day| Day::Weekday { day, next: true }),
        preceded((word("this"), space1), weekday).map(|day| Day::Weekday { day, next: false }),
        preceded(
            (word("on"), space1),
            alt((date.map(Day::Date), calendar_day, plain_weekday)),
        ),
        date.map(Day::Date),
        calendar_day,
        plain_weekday,
    ))
    .parse_next(input)
}

/// A date without a year: "the 15th", "15th", "march 3", "3rd of march", "3 march", "24.12".
fn calendar_day(input: &mut &str) -> ModalResult<Day> {
    alt((
        // "24.12", "02.05", "24.12.2026"
        dot_date,
        // "march 3", "march 3rd"
        (month_name, space1, ordinal).map(|(month, _, day)| Day::Yearly { month, day }),
        // "3rd of march", "3 march"
        (ordinal, space1, opt((word("of"), space1)), month_name)
            .map(|(day, _, _, month)| Day::Yearly { month, day }),
        // "the 15th", "15th" (not a bare number: "5 things" isn't a date)
        preceded(opt((word("the"), space1)), ordinal_only).map(Day::Monthly),
    ))
    .parse_next(input)
}

/// "24.12", "02.05", "24.12.2026". Without a year, the month must be two digits (like
/// "24.12" or "02.05") so decimal numbers like "2.5 kg" aren't read as May 2nd.
fn dot_date(input: &mut &str) -> ModalResult<Day> {
    let day = day_number.parse_next(input)?;
    '.'.parse_next(input)?;
    let month_str: &str = take_while(1..=2, |c: char| c.is_ascii_digit()).parse_next(input)?;
    let month: u32 = month_str
        .parse()
        .map_err(|_| ErrMode::Backtrack(ContextError::new()))?;
    if !(1..=12).contains(&month) {
        return backtrack();
    }
    let year = opt(preceded('.', year_number)).parse_next(input)?;
    token_end.parse_next(input)?;
    if year.is_none() {
        // Reject single-digit months without a year ("2.5 kg") and version numbers ("1.12.3").
        let dot_digit = input
            .strip_prefix('.')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
        if month_str.len() < 2 || dot_digit {
            return backtrack();
        }
    }
    match year {
        Some(year) => NaiveDate::from_ymd_opt(year, month, day)
            .map(Day::Date)
            .ok_or_else(|| ErrMode::Backtrack(ContextError::new())),
        None => Ok(Day::Yearly { month, day }),
    }
}

/// "3", "3rd", "15th": a day of the month, 1 to 31.
fn ordinal(input: &mut &str) -> ModalResult<u32> {
    let day = day_number.parse_next(input)?;
    opt(any_word(&["st", "nd", "rd", "th"])).parse_next(input)?;
    token_end.parse_next(input)?;
    Ok(day)
}

/// "3rd", "15th": like [`ordinal`], but the suffix is required.
fn ordinal_only(input: &mut &str) -> ModalResult<u32> {
    let day = day_number.parse_next(input)?;
    any_word(&["st", "nd", "rd", "th"]).parse_next(input)?;
    token_end.parse_next(input)?;
    Ok(day)
}

fn day_number(input: &mut &str) -> ModalResult<u32> {
    let n: u32 = take_while(1..=2, |c: char| c.is_ascii_digit())
        .parse_to()
        .parse_next(input)?;
    if (1..=31).contains(&n) {
        Ok(n)
    } else {
        backtrack()
    }
}

fn year_number(input: &mut &str) -> ModalResult<i32> {
    take_while(4, |c: char| c.is_ascii_digit())
        .parse_to()
        .parse_next(input)
}

/// "january", "jan", … as 1 to 12.
fn month_name(input: &mut &str) -> ModalResult<u32> {
    let name = any_word(&[
        "january",
        "jan",
        "february",
        "feb",
        "march",
        "mar",
        "april",
        "apr",
        "may",
        "june",
        "jun",
        "july",
        "jul",
        "august",
        "aug",
        "september",
        "sept",
        "sep",
        "october",
        "oct",
        "november",
        "nov",
        "december",
        "dec",
    ])
    .parse_next(input)?;
    Ok(match name[..3].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        _ => 12,
    })
}

fn plain_weekday(input: &mut &str) -> ModalResult<Day> {
    weekday
        .map(|day| Day::Weekday { day, next: false })
        .parse_next(input)
}

fn weekday(input: &mut &str) -> ModalResult<Weekday> {
    let name = any_word(&[
        "monday",
        "mon",
        "tuesday",
        "tues",
        "tue",
        "wednesday",
        "wed",
        "thursday",
        "thurs",
        "thur",
        "thu",
        "friday",
        "fri",
        "saturday",
        "sat",
        "sunday",
        "sun",
    ])
    .parse_next(input)?;
    // The first three letters are enough to tell the days apart.
    let day = match name[..3].to_ascii_lowercase().as_str() {
        "mon" => Weekday::Mon,
        "tue" => Weekday::Tue,
        "wed" => Weekday::Wed,
        "thu" => Weekday::Thu,
        "fri" => Weekday::Fri,
        "sat" => Weekday::Sat,
        _ => Weekday::Sun,
    };
    Ok(day)
}

/// "2026-12-24"
fn date(input: &mut &str) -> ModalResult<NaiveDate> {
    let year = take_while(4, |c: char| c.is_ascii_digit())
        .parse_to()
        .parse_next(input)?;
    let month = preceded('-', two_digits).parse_next(input)?;
    let day = preceded('-', two_digits).parse_next(input)?;
    token_end.parse_next(input)?;
    match NaiveDate::from_ymd_opt(year, month, day) {
        Some(date) => Ok(date),
        None => backtrack(),
    }
}

/// "CET", "Europe/Oslo"
fn zone(input: &mut &str) -> ModalResult<Tz> {
    let name = take_while(1.., |c: char| {
        c.is_ascii_alphanumeric() || "/_+-".contains(c)
    })
    .parse_next(input)?;
    match lookup_zone(name) {
        Some(zone) => Ok(zone),
        None => backtrack(),
    }
}

// ---------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------

/// Succeeds when the next character is not a letter, digit, or apostrophe (so "2.125",
/// "2.12kg" or "2026-12-245" isn't read as a prefix date).
fn token_end(input: &mut &str) -> ModalResult<()> {
    not(one_of(|c: char| {
        c.is_alphanumeric() || c == '\'' || c == '’'
    }))
    .parse_next(input)
}

/// Matches `w` ignoring case, as a whole word: "in" matches "in 2h" but not "inside".
/// Digits may follow, so "h" still matches in "2h30m". An apostrophe counts as part of the
/// word, so "tomorrow's standup" isn't read as "tomorrow".
fn word<'s>(w: &'static str) -> impl Parser<&'s str, &'s str, ErrMode<ContextError>> {
    terminated(
        literal(Caseless(w)),
        not(one_of(|c: char| c.is_alphabetic() || c == '\'' || c == '’')),
    )
}

/// The first of `words` that matches, tried in order.
fn any_word<'s>(
    words: &'static [&'static str],
) -> impl Parser<&'s str, &'s str, ErrMode<ContextError>> {
    move |input: &mut &'s str| {
        for w in words {
            let start = *input;
            if let Ok(found) = word(w).parse_next(input) {
                return Ok(found);
            }
            *input = start;
        }
        backtrack()
    }
}

fn two_digits(input: &mut &str) -> ModalResult<u32> {
    take_while(2, |c: char| c.is_ascii_digit())
        .parse_to()
        .parse_next(input)
}

/// "No match here, try something else."
fn backtrack<T>() -> ModalResult<T> {
    Err(ErrMode::Backtrack(ContextError::new()))
}

fn describe(what: &'static str) -> StrContext {
    StrContext::Expected(StrContextValue::Description(what))
}

/// The description attached with `.context(describe(...))`, for error messages.
fn expected(err: &ContextError) -> &'static str {
    err.context()
        .find_map(|c| match c {
            StrContext::Expected(StrContextValue::Description(d)) => Some(*d),
            _ => None,
        })
        .unwrap_or("a time")
}

/// Strips the glue around a message: "in 2h: to check the oven" becomes "check the oven",
/// and "in 2h and call mom" becomes "call mom".
fn clean_message(s: &str) -> String {
    let s = s.trim().trim_start_matches([':', '-', ',']).trim_start();
    let s = strip_word(s, "and ");
    let s = strip_word(s, "to ");
    s.trim()
        .trim_end_matches([':', '-', ','])
        .trim_end()
        .to_string()
}

/// `s` without `word` at its start, ignoring case.
fn strip_word<'s>(s: &'s str, word: &str) -> &'s str {
    match s.get(..word.len()) {
        Some(start) if start.eq_ignore_ascii_case(word) => &s[word.len()..],
        _ => s,
    }
}

/// Adds `n` units to `t`. Years, months, weeks and days move the date on the calendar in
/// `zone` and keep the clock time there, so summer time doesn't shift the hour and "in 1
/// month" on Jan 31 in Tokyo is Feb 28 in Tokyo. Hours, minutes and seconds are exact.
fn add(t: DateTime<Utc>, n: u32, unit: Unit, zone: Tz) -> Option<DateTime<Utc>> {
    let n64 = i64::from(n);
    let local = t.with_timezone(&zone).naive_local();
    let moved = match unit {
        Unit::Year => local.checked_add_months(Months::new(n.checked_mul(12)?)),
        Unit::Month => local.checked_add_months(Months::new(n)),
        Unit::Week => local.checked_add_days(Days::new(u64::from(n) * 7)),
        Unit::Day => local.checked_add_days(Days::new(n.into())),
        Unit::Hour => return t.checked_add_signed(TimeDelta::try_hours(n64)?),
        Unit::Minute => return t.checked_add_signed(TimeDelta::try_minutes(n64)?),
        Unit::Second => return t.checked_add_signed(TimeDelta::try_seconds(n64)?),
    }?;
    to_utc(zone, moved.date(), moved.time()).ok()
}

/// A wall-clock time in `zone` as UTC. When summer time skips that hour, the hour after
/// is used; when the hour happens twice, the first one is used.
fn to_utc(zone: Tz, date: NaiveDate, time: NaiveTime) -> Result<DateTime<Utc>, String> {
    let local = date.and_time(time);
    zone.from_local_datetime(&local)
        .earliest()
        .or_else(|| {
            zone.from_local_datetime(&(local + TimeDelta::hours(1)))
                .earliest()
        })
        .map(|t| t.with_timezone(&Utc))
        .ok_or_else(|| format!("{local} doesn't exist in {zone}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_on_its_own() {
        assert!(matches!(parse_when("in 2h"), Ok(When::In(_))));
        assert!(matches!(
            parse_when(" tomorrow at 9am "),
            Ok(When::At { .. })
        ));
        assert!(parse_when("in 2h to cook").is_err());
        assert!(parse_when("in soon").is_err());
        assert!(parse_when("whenever").is_err());
    }

    /// Sunday 2026-02-22 12:00 UTC, the same reference time as the Go tests.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 2, 22, 12, 0, 0).unwrap()
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    /// Parses and resolves with UTC as the user's timezone.
    fn run(text: &str) -> (DateTime<Utc>, String) {
        run_in(text, now(), Tz::UTC)
    }

    fn run_in(text: &str, now: DateTime<Utc>, home: Tz) -> (DateTime<Utc>, String) {
        let parsed = parse_reminder(text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        let at = resolve(&parsed.when, now, home).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        (at, parsed.message)
    }

    // Ported from voltgpt's parse_test.go.
    #[test]
    fn relative_times() {
        let cases = [
            (
                "in 2h to check the oven",
                TimeDelta::hours(2),
                "check the oven",
            ),
            (
                "in 30m: buy groceries",
                TimeDelta::minutes(30),
                "buy groceries",
            ),
            ("in 2h30m meeting", TimeDelta::minutes(150), "meeting"),
            ("in 1 hour dentist", TimeDelta::hours(1), "dentist"),
            ("in 30 minutes call mom", TimeDelta::minutes(30), "call mom"),
            ("in 7 days workout", TimeDelta::days(7), "workout"),
            ("in 1y update CV", TimeDelta::days(365), "update CV"),
            ("in 2 years tax", TimeDelta::days(730), "tax"),
            // New in Vivy.
            ("in 1 week 2 days stretch", TimeDelta::days(9), "stretch"),
            (
                "in 1 week and 2 days stretch",
                TimeDelta::days(9),
                "stretch",
            ),
            ("in 1h, 15 mins tea", TimeDelta::minutes(75), "tea"),
            ("in 2h and call mom", TimeDelta::hours(2), "call mom"),
            ("in 2h and to call mom", TimeDelta::hours(2), "call mom"),
            ("IN 2H shout", TimeDelta::hours(2), "shout"),
            ("in 3 months renew", TimeDelta::days(89), "renew"),
        ];
        for (text, delta, message) in cases {
            let (at, msg) = run(text);
            assert_eq!(at - now(), delta, "{text}");
            assert_eq!(msg, message, "{text}");
        }
    }

    // Ported from voltgpt's parse_test.go.
    #[test]
    fn absolute_times() {
        assert_eq!(
            run("at 2026-03-01 15:04 check it"),
            (utc(2026, 3, 1, 15, 4), "check it".into())
        );
        assert_eq!(
            run("at 2026-03-01 15:04 EST check it"),
            (utc(2026, 3, 1, 20, 4), "check it".into())
        );
        // Still ahead today.
        assert_eq!(run("at 15:00 reminder").0, utc(2026, 2, 22, 15, 0));
        // Already passed today, so tomorrow.
        assert_eq!(run("at 10:00 reminder").0, utc(2026, 2, 23, 10, 0));
    }

    #[test]
    fn clock_forms() {
        assert_eq!(run("at 3pm x").0, utc(2026, 2, 22, 15, 0));
        assert_eq!(run("at 3:30 pm x").0, utc(2026, 2, 22, 15, 30));
        assert_eq!(
            run("at 12:30:15 x").0,
            utc(2026, 2, 22, 12, 30) + TimeDelta::seconds(15)
        );
        assert_eq!(run("at noon x").0, utc(2026, 2, 23, 12, 0));
        assert_eq!(run("at midnight x").0, utc(2026, 2, 23, 0, 0));
        assert_eq!(run("at 12am x").0, utc(2026, 2, 23, 0, 0));
        assert_eq!(run("at 12pm x").0, utc(2026, 2, 23, 12, 0));
        // A leading zero.
        assert_eq!(run("at 08:30 x").0, utc(2026, 2, 23, 8, 30));
        assert_eq!(run("at 00:05 x").0, utc(2026, 2, 23, 0, 5));
    }

    #[test]
    fn days() {
        assert_eq!(
            run("tomorrow at 3pm call mom"),
            (utc(2026, 2, 23, 15, 0), "call mom".into())
        );
        assert_eq!(run("tomorrow").0, utc(2026, 2, 23, 9, 0));
        assert_eq!(
            run("friday dentist"),
            (utc(2026, 2, 27, 9, 0), "dentist".into())
        );
        assert_eq!(run("on fri dentist").0, utc(2026, 2, 27, 9, 0));
        assert_eq!(run("at 9:00 friday x").0, utc(2026, 2, 27, 9, 0));
        // Today is Sunday: plain "sunday" is today while the time is ahead...
        assert_eq!(run("sunday at 13:00 x").0, utc(2026, 2, 22, 13, 0));
        // ...and next week once it has passed.
        assert_eq!(run("sunday at 11:00 x").0, utc(2026, 3, 1, 11, 0));
        // "next sunday" is never today.
        assert_eq!(run("next sunday at 13:00 x").0, utc(2026, 3, 1, 13, 0));
        assert_eq!(run("next monday x").0, utc(2026, 2, 23, 9, 0));
        assert_eq!(
            run("on 2026-12-24 at 18:00 CET christmas"),
            (utc(2026, 12, 24, 17, 0), "christmas".into())
        );
        assert_eq!(run("2026-12-24 x").0, utc(2026, 12, 24, 9, 0));
    }

    #[test]
    fn day_first_time_last() {
        assert_eq!(
            run("tomorrow call mom at 5pm"),
            (utc(2026, 2, 23, 17, 0), "call mom".into())
        );
        assert_eq!(
            run("friday dentist at 3:30pm CET."),
            (utc(2026, 2, 27, 14, 30), "dentist".into())
        );
        // A time in the middle of the message stays in the message.
        assert_eq!(
            run("tomorrow at 3pm is the deadline"),
            (utc(2026, 2, 23, 15, 0), "is the deadline".into())
        );
        assert_eq!(
            run("tomorrow meet at 5pm friday"),
            (utc(2026, 2, 23, 9, 0), "meet at 5pm friday".into())
        );
    }

    #[test]
    fn apostrophe_ends_no_word() {
        assert_eq!(
            run("tomorrow's standup at 3pm"),
            (utc(2026, 2, 22, 15, 0), "tomorrow's standup".into())
        );
        assert_eq!(run("friday’s game at 3pm").1, "friday’s game");
    }

    #[test]
    fn calendar_units_follow_the_users_zone() {
        // Jan 31 00:00 in Tokyo is Jan 30 in UTC; a month later is Feb 28 in Tokyo.
        let tokyo_jan_31 = utc(2026, 1, 30, 15, 0);
        assert_eq!(
            run_in("in 1 month x", tokyo_jan_31, Tz::Asia__Tokyo).0,
            utc(2026, 2, 27, 15, 0)
        );
        // New York moves to summer time on Mar 8: "in 1 day" keeps 12:00 on the clock,
        // "in 24h" doesn't.
        let ny_noon = utc(2026, 3, 7, 17, 0);
        assert_eq!(
            run_in("in 1 day x", ny_noon, Tz::America__New_York).0,
            utc(2026, 3, 8, 16, 0)
        );
        assert_eq!(
            run_in("in 1 week x", ny_noon, Tz::America__New_York).0,
            utc(2026, 3, 14, 16, 0)
        );
        assert_eq!(
            run_in("in 24h x", ny_noon, Tz::America__New_York).0,
            utc(2026, 3, 8, 17, 0)
        );
    }

    #[test]
    fn zones() {
        assert_eq!(run("at 16:30 Europe/Oslo x").0, utc(2026, 2, 22, 15, 30));
        assert_eq!(run("at 16:30 europe/oslo x").0, utc(2026, 2, 22, 15, 30));
        // CET follows summer time, unlike Go's fixed offsets.
        let july = utc(2026, 7, 1, 8, 0);
        assert_eq!(
            run_in("at 16:30 CET x", july, Tz::UTC).0,
            utc(2026, 7, 1, 14, 30)
        );
        // Without a zone in the text, the user's own zone is used.
        assert_eq!(
            run_in("at 15:00 x", now(), Tz::America__New_York).0,
            utc(2026, 2, 22, 20, 0)
        );
        // Words that happen to be tz names stay part of the message.
        assert_eq!(run("at 5pm turkey in the oven").1, "turkey in the oven");
    }

    #[test]
    fn time_at_the_end() {
        assert_eq!(
            run("to check the oven in 2h"),
            (now() + TimeDelta::hours(2), "check the oven".into())
        );
        assert_eq!(
            run("call mom tomorrow at 3pm"),
            (utc(2026, 2, 23, 15, 0), "call mom".into())
        );
        assert_eq!(
            run("meet at the station at 5pm."),
            (utc(2026, 2, 22, 17, 0), "meet at the station".into())
        );
    }

    #[test]
    fn errors() {
        let err = parse_reminder("something").unwrap_err();
        assert_eq!(err, "I couldn't find a time in that.");

        let err = parse_reminder("in nothing").unwrap_err();
        assert!(err.contains("\"nothing\""), "{err}");
        assert!(err.contains("duration"), "{err}");

        let err = parse_reminder("at invalid-date here").unwrap_err();
        assert!(err.contains("\"invalid-date\""), "{err}");

        // "5 dogs" is not a duration.
        assert!(parse_reminder("in 5 dogs").is_err());
        // A bare hour is too vague.
        assert!(parse_reminder("at 5 o'clock").is_err());

        let past = parse_reminder("on 2020-01-01 x").unwrap();
        assert!(resolve(&past.when, now(), Tz::UTC).is_err());
    }

    /// Parses a repeat and lists its next few times after `now`, in UTC.
    fn repeats(text: &str, home: Tz, count: usize) -> (Vec<DateTime<Utc>>, String) {
        let parsed = parse_reminder(text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        let When::Every(repeat) = parsed.when else {
            panic!("{text:?} isn't a repeat");
        };
        let mut times = Vec::new();
        let mut at = now();
        for _ in 0..count {
            at = next_repeat(&repeat, at, home).unwrap();
            times.push(at);
        }
        (times, parsed.message)
    }

    #[test]
    fn recurring_days() {
        // now() is Sunday 2026-02-22 12:00 UTC.
        assert_eq!(
            repeats("every day at 15:00 water the plants", Tz::UTC, 2),
            (
                vec![utc(2026, 2, 22, 15, 0), utc(2026, 2, 23, 15, 0)],
                "water the plants".into()
            )
        );
        // 09:00 when no time is given; today's has passed.
        assert_eq!(
            repeats("every day x", Tz::UTC, 1).0,
            [utc(2026, 2, 23, 9, 0)]
        );
        // Weekdays skip Saturday and Sunday.
        assert_eq!(
            repeats("every weekday at 8:30 standup", Tz::UTC, 6).0,
            [
                utc(2026, 2, 23, 8, 30),
                utc(2026, 2, 24, 8, 30),
                utc(2026, 2, 25, 8, 30),
                utc(2026, 2, 26, 8, 30),
                utc(2026, 2, 27, 8, 30),
                utc(2026, 3, 2, 8, 30),
            ]
        );
        assert_eq!(
            repeats("every monday at 9am take out the trash", Tz::UTC, 2),
            (
                vec![utc(2026, 2, 23, 9, 0), utc(2026, 3, 2, 9, 0)],
                "take out the trash".into()
            )
        );
        // A Sunday rule on a Sunday: today while the time is ahead.
        assert_eq!(
            repeats("every sun at 13:00 x", Tz::UTC, 1).0,
            [utc(2026, 2, 22, 13, 0)]
        );
        // At the end of the message, with a zone, in the user's zone.
        assert_eq!(
            repeats("stretch every day at 18:00 CET", Tz::UTC, 1),
            (vec![utc(2026, 2, 22, 17, 0)], "stretch".into())
        );
        assert_eq!(
            repeats("every day at 15:00 x", Tz::America__New_York, 1).0,
            [utc(2026, 2, 22, 20, 0)]
        );
    }

    #[test]
    fn recurring_days_keep_the_clock_through_summer_time() {
        // New York moves to summer time on Mar 8: 09:00 stays 09:00 there.
        let (times, _) = repeats("every day at 9:00 America/New_York x", Tz::UTC, 16);
        // 07:00 in New York now, so today's 09:00 is first.
        assert_eq!(times[0], utc(2026, 2, 22, 14, 0));
        assert_eq!(times[14], utc(2026, 3, 8, 13, 0));
        assert_eq!(times[15], utc(2026, 3, 9, 13, 0));
    }

    #[test]
    fn recurring_intervals() {
        assert_eq!(
            repeats("every 2 hours drink water", Tz::UTC, 2),
            (
                vec![now() + TimeDelta::hours(2), now() + TimeDelta::hours(4)],
                "drink water".into()
            )
        );
        assert_eq!(
            repeats("every hour x", Tz::UTC, 1).0,
            [now() + TimeDelta::hours(1)]
        );
        assert_eq!(
            repeats("every 3 days x", Tz::UTC, 1).0,
            [now() + TimeDelta::days(3)]
        );
        assert_eq!(
            repeats("every week x", Tz::UTC, 1).0,
            [now() + TimeDelta::days(7)]
        );
        // Too often, or never.
        let err = parse_reminder("every 5 minutes x").unwrap_err();
        assert!(err.contains("every day at 9:00"), "{err}");
        assert!(parse_reminder("every 0 hours x").is_err());
        assert!(parse_reminder("every now and then").is_err());
        // "everyone" is not "every".
        assert!(parse_reminder("everyone at 5pm").is_ok_and(|p| matches!(p.when, When::At { .. })));
    }

    #[test]
    fn repeats_are_saved_as_text() {
        for (text, saved) in [
            ("every day x", "every day at 9:00 Europe/Oslo"),
            (
                "every weekday at 08:30 x",
                "every weekday at 8:30 Europe/Oslo",
            ),
            (
                "every fri at 5pm CET x",
                "every friday at 17:00 Europe/Paris",
            ),
            ("every 2h x", "every 2 hours"),
            ("every hour x", "every hour"),
            ("every 3 days x", "every 3 days Europe/Oslo"),
            ("every month x", "every month Europe/Oslo"),
        ] {
            let parsed = parse_reminder(text).unwrap();
            let When::Every(repeat) = parsed.when else {
                panic!("{text:?}");
            };
            let described = describe_repeat(&repeat, Tz::Europe__Oslo);
            assert_eq!(described, saved, "{text}");
            // Read back, it means the same, now with the zone written out.
            let back = parse_repeat(&described)
                .unwrap_or_else(|| panic!("{described:?}: {:?}", parse_when(&described)));
            assert_eq!(describe_repeat(&back, Tz::UTC), saved, "{text}");
        }
        assert_eq!(parse_repeat("in 2h"), None);
    }

    #[test]
    fn zone_lookup() {
        assert_eq!(lookup_zone("cest"), Some(Tz::Europe__Paris));
        assert_eq!(lookup_zone("America/New_York"), Some(Tz::America__New_York));
        assert_eq!(lookup_zone("Turkey"), None);
        assert_eq!(lookup_zone("Mars/Base"), None);
    }
    #[test]
    fn plainer_durations() {
        let cases = [
            ("in an hour tea", TimeDelta::hours(1), "tea"),
            ("in a minute tea", TimeDelta::minutes(1), "tea"),
            ("in half an hour tea", TimeDelta::minutes(30), "tea"),
            ("in 1.5 hours tea", TimeDelta::minutes(90), "tea"),
            ("in 1h30 tea", TimeDelta::minutes(90), "tea"),
            ("in an hour and a half tea", TimeDelta::minutes(90), "tea"),
            ("in 2.5 days tea", TimeDelta::hours(60), "tea"),
            ("tea in half an hour", TimeDelta::minutes(30), "tea"),
        ];
        for (text, delta, message) in cases {
            let (at, msg) = run(text);
            assert_eq!(at - now(), delta, "{text}");
            assert_eq!(msg, message, "{text}");
        }
    }

    #[test]
    fn plainer_days() {
        // now() is Sunday 2026-02-22 12:00 UTC.
        let cases = [
            ("tomorrow evening dinner", utc(2026, 2, 23, 18, 0), "dinner"),
            ("tomorrow morning run", utc(2026, 2, 23, 9, 0), "run"),
            (
                "tomorrow in the afternoon nap",
                utc(2026, 2, 23, 14, 0),
                "nap",
            ),
            ("tonight game", utc(2026, 2, 22, 20, 0), "game"),
            ("game tonight", utc(2026, 2, 22, 20, 0), "game"),
            ("this friday party", utc(2026, 2, 27, 9, 0), "party"),
            ("next week review", utc(2026, 3, 1, 9, 0), "review"),
            (
                "next week at 10:00 review",
                utc(2026, 3, 1, 10, 0),
                "review",
            ),
            ("on the 15th rent", utc(2026, 3, 15, 9, 0), "rent"),
            ("15th rent", utc(2026, 3, 15, 9, 0), "rent"),
            ("march 3 dentist", utc(2026, 3, 3, 9, 0), "dentist"),
            (
                "on march 3rd at 2pm dentist",
                utc(2026, 3, 3, 14, 0),
                "dentist",
            ),
            ("3rd of march dentist", utc(2026, 3, 3, 9, 0), "dentist"),
            ("3 mar dentist", utc(2026, 3, 3, 9, 0), "dentist"),
            ("24.12 presents", utc(2026, 12, 24, 9, 0), "presents"),
            ("24.12.2027 presents", utc(2027, 12, 24, 9, 0), "presents"),
            // A date that has passed this year rolls to next year.
            ("january 5 taxes", utc(2027, 1, 5, 9, 0), "taxes"),
            // Time first, day last.
            (
                "at 5pm call mom tomorrow",
                utc(2026, 2, 23, 17, 0),
                "call mom",
            ),
            (
                "at 9:00 standup on monday",
                utc(2026, 2, 23, 9, 0),
                "standup",
            ),
        ];
        for (text, at, message) in cases {
            assert_eq!(run(text), (at, message.into()), "{text}");
        }
        // "5 things" is not a date, and neither is "at 10am CT scan" a scan in Chicago.
        assert_eq!(run("5 things to do tomorrow").1, "5 things to do");
    }

    #[test]
    fn plainer_repeats() {
        let (times, msg) = repeats("daily stretch", Tz::UTC, 2);
        assert_eq!(times, [utc(2026, 2, 23, 9, 0), utc(2026, 2, 24, 9, 0)]);
        assert_eq!(msg, "stretch");

        let (times, _) = repeats("daily at 10:00 report", Tz::UTC, 1);
        assert_eq!(times, [utc(2026, 2, 23, 10, 0)]);

        let (times, _) = repeats("weekly report", Tz::UTC, 1);
        assert_eq!(times, [utc(2026, 3, 1, 12, 0)]);

        let (times, _) = repeats("monthly rent", Tz::UTC, 1);
        assert_eq!(times, [utc(2026, 3, 22, 12, 0)]);

        let (times, _) = repeats("every other week laundry", Tz::UTC, 1);
        assert_eq!(times, [utc(2026, 3, 8, 12, 0)]);

        let (times, _) = repeats("every weekend sleep in", Tz::UTC, 1);
        assert_eq!(times, [utc(2026, 2, 28, 9, 0)]);

        let (times, _) = repeats("every day in the evening walk", Tz::UTC, 1);
        assert_eq!(times, [utc(2026, 2, 22, 18, 0)]);
    }

    #[test]
    fn plainer_errors() {
        let err = parse_reminder("tomorrow at 7 call").unwrap_err();
        assert!(err.contains("7:00 or 7pm"), "{err}");

        let err = parse_reminder("every monday and wednesday standup").unwrap_err();
        assert!(err.contains("one weekday"), "{err}");

        let err = parse_reminder("every other monday standup").unwrap_err();
        assert!(err.contains("every other week"), "{err}");

        let err = parse_reminder("weekly at 10:00 report").unwrap_err();
        assert!(err.contains("every monday at 10:00"), "{err}");

        let err = parse_reminder("in 2 weeks on friday review").unwrap_err();
        assert!(err.contains("more than one time"), "{err}");
        assert!(err.contains("\"on friday\""), "{err}");

        // Not a date: 31.02 doesn't exist and 5 isn't a day on its own.
        assert!(parse_reminder("31.02.2026 nope").is_err());
        assert_eq!(
            parse_reminder("5 nope").unwrap_err(),
            "I couldn't find a time in that."
        );
    }

    #[test]
    fn repeats_read_in_the_viewers_zone() {
        let oslo = Tz::Europe__Oslo;
        assert_eq!(
            repeat_for_display("every day at 9:00 Europe/Oslo", oslo),
            "every day at 9:00"
        );
        assert_eq!(
            repeat_for_display("every day at 9:00 Europe/Oslo", Tz::UTC),
            "every day at 9:00 in Europe/Oslo"
        );
        assert_eq!(repeat_for_display("every 2 hours", oslo), "every 2 hours");
        assert_eq!(
            repeat_for_display("every 3 days Europe/Oslo", oslo),
            "every 3 days"
        );
        assert_eq!(repeat_for_display("not a repeat", oslo), "not a repeat");
    }

    #[test]
    fn two_letter_zones_need_capitals() {
        assert_eq!(lookup_zone("CT"), Some(Tz::America__Chicago));
        assert_eq!(lookup_zone("ct"), None);
        assert_eq!(lookup_zone("et"), None);
        assert_eq!(run("at 5pm et voilà").1, "et voilà");
        assert_eq!(
            run("at 5pm ET voilà"),
            (utc(2026, 2, 22, 22, 0), "voilà".into())
        );
    }

    #[test]
    fn every_1_day_round_trips_as_interval() {
        let parsed = parse_reminder("every 1 day stretch").unwrap();
        let When::Every(repeat) = parsed.when else {
            panic!("expected repeat");
        };
        assert_eq!(repeat.rule, Rule::Interval(1, Unit::Day));
        let saved = describe_repeat(&repeat, Tz::Europe__Oslo);
        assert_eq!(saved, "every 1 day Europe/Oslo");
        // Reading it back must stay Rule::Interval(1, Unit::Day), not mutate into Rule::Daily.
        let back = parse_repeat(&saved).unwrap();
        assert_eq!(back.rule, Rule::Interval(1, Unit::Day));
        assert_eq!(back.zone, Some(Tz::Europe__Oslo));
        assert_eq!(repeat_for_display(&saved, Tz::Europe__Oslo), "every 1 day");
        assert_eq!(
            repeat_for_display(&saved, Tz::UTC),
            "every 1 day in Europe/Oslo"
        );
    }

    #[test]
    fn monthly_day_skips_shorter_months() {
        // Jan 30 10:00 -> Feb has no 30th -> Mar 30 09:00.
        assert_eq!(
            run_in("on the 30th rent", utc(2026, 1, 30, 10, 0), Tz::UTC),
            (utc(2026, 3, 30, 9, 0), "rent".into())
        );
        // Mar 31 10:00 -> Apr has no 31st -> May 31 09:00.
        assert_eq!(
            run_in("on the 31st report", utc(2026, 3, 31, 10, 0), Tz::UTC),
            (utc(2026, 5, 31, 9, 0), "report".into())
        );
        // Feb 15 -> Feb has no 31st -> Mar 31 09:00.
        assert_eq!(
            run_in("31st report", utc(2026, 2, 15, 10, 0), Tz::UTC),
            (utc(2026, 3, 31, 9, 0), "report".into())
        );
    }

    #[test]
    fn feb_29_advances_to_next_leap_year() {
        // 2026 is not a leap year; next Feb 29 is 2028.
        assert_eq!(
            run_in("feb 29 leap day", utc(2026, 2, 22, 12, 0), Tz::UTC),
            (utc(2028, 2, 29, 9, 0), "leap day".into())
        );
        // Past 09:00 on 2028-02-29 -> 2032-02-29.
        assert_eq!(
            run_in("feb 29 leap day", utc(2028, 2, 29, 10, 0), Tz::UTC),
            (utc(2032, 2, 29, 9, 0), "leap day".into())
        );
        // Impossible dates still fail.
        let bad = parse_reminder("feb 30 nope").unwrap();
        assert!(resolve(&bad.when, now(), Tz::UTC).is_err());
    }

    #[test]
    fn zero_durations_are_rejected() {
        for text in ["in 0s x", "in 0m x", "in 0h 0m x", "in 0.0 hours x"] {
            assert!(parse_reminder(text).is_err(), "{text} should fail");
        }
        assert!(parse_when("in 0s").is_err());
        // Fractional non-zero durations still work.
        assert_eq!(
            run("in 0.5 hours tea"),
            (now() + TimeDelta::minutes(30), "tea".into())
        );
    }

    #[test]
    fn decimals_and_joined_tokens_are_not_dates() {
        // "2.5 kg in 1h" must not be misparsed as May 2nd.
        assert_eq!(
            run("2.5 kg in 1h"),
            (now() + TimeDelta::hours(1), "2.5 kg".into())
        );
        assert_eq!(
            run("2.5kg in 1h"),
            (now() + TimeDelta::hours(1), "2.5kg".into())
        );
        assert_eq!(
            run("2.125 kg in 1h"),
            (now() + TimeDelta::hours(1), "2.125 kg".into())
        );
        assert_eq!(
            run("1.12.3 release in 1h"),
            (now() + TimeDelta::hours(1), "1.12.3 release".into())
        );
        assert_eq!(
            run("march 300 in 1h"),
            (now() + TimeDelta::hours(1), "march 300".into())
        );
        // Real European dates with 2-digit months or explicit years still work.
        assert_eq!(
            run("02.05 presents"),
            (utc(2026, 5, 2, 9, 0), "presents".into())
        );
        assert_eq!(
            run("2.5.2026 presents"),
            (utc(2026, 5, 2, 9, 0), "presents".into())
        );
    }

    #[test]
    fn minute_repeats_and_min_interval_enforcement() {
        // Default `parse_when` still refuses minutes for reminders.
        assert!(parse_when("every 30 minutes").is_err());

        // `parse_when_with_minutes` accepts minute repeats and round-trips through describe/parse.
        let When::Every(thirty) = parse_when_with_minutes("every 30 minutes").unwrap() else {
            panic!("expected repeat");
        };
        assert_eq!(thirty.rule, Rule::Interval(30, Unit::Minute));
        assert_eq!(repeat_interval_minutes(&thirty), 30);
        assert!(check_min_interval(&thirty, 30).is_ok());
        assert!(check_min_interval(&thirty, 60).is_err());

        let saved = describe_repeat(&thirty, Tz::Europe__Oslo);
        assert_eq!(saved, "every 30 minutes");
        let parsed = parse_repeat(&saved).unwrap();
        assert_eq!(parsed.rule, Rule::Interval(30, Unit::Minute));
        assert_eq!(repeat_for_display(&saved, Tz::UTC), "every 30 minutes");

        // Anchored stepping for minute intervals doesn't drift.
        let base = utc(2026, 2, 22, 12, 0);
        let next = next_repeat_after(&thirty, base, base + TimeDelta::minutes(5), Tz::UTC).unwrap();
        assert_eq!(next, base + TimeDelta::minutes(30));
        let catchup =
            next_repeat_after(&thirty, base, base + TimeDelta::minutes(65), Tz::UTC).unwrap();
        assert_eq!(catchup, base + TimeDelta::minutes(90));

        // Too-frequent rules fail check_min_interval.
        let When::Every(ten) = parse_when_with_minutes("every 10m").unwrap() else {
            panic!("expected repeat");
        };
        let err = check_min_interval(&ten, 30).unwrap_err();
        assert!(err.contains("30 minutes"), "{err}");

        // Seconds are still refused even with `parse_when_with_minutes`.
        assert!(parse_when_with_minutes("every 30 seconds").is_err());
        assert!(parse_when_with_minutes("every 0 minutes").is_err());

        // Hourly/daily/weekly intervals check properly against larger minimums.
        let When::Every(hourly) = parse_when_with_minutes("every hour").unwrap() else {
            panic!("expected repeat");
        };
        assert!(check_min_interval(&hourly, 60).is_ok());
        assert!(check_min_interval(&hourly, 120).is_err());

        let When::Every(daily) = parse_when_with_minutes("every day at 9:00").unwrap() else {
            panic!("expected repeat");
        };
        assert_eq!(repeat_interval_minutes(&daily), 1440);
        assert!(check_min_interval(&daily, 1440).is_ok());
    }

    #[test]
    fn monthly_day_of_month_repeats() {
        for input in [
            "every month on the 1st at 9:00",
            "every month on 1st at 9:00",
            "every month the 1st at 9:00",
            "monthly on the 1st at 9:00",
            "every 1st of the month at 9:00",
            "every 1st at 9:00",
        ] {
            let When::Every(rep) = parse_when_with_minutes(input).unwrap() else {
                panic!("expected repeat for {input:?}");
            };
            assert_eq!(rep.rule, Rule::Monthly(1), "for {input:?}");
            assert_eq!(
                rep.time,
                Some(NaiveTime::from_hms_opt(9, 0, 0).unwrap()),
                "for {input:?}"
            );
            assert_eq!(
                describe_repeat(&rep, Tz::Europe__Oslo),
                "every month on the 1st at 9:00 Europe/Oslo"
            );
        }

        // Plain "every month" and "monthly" still parse as 1-month intervals.
        let When::Every(plain_month) = parse_when_with_minutes("every month").unwrap() else {
            panic!("expected repeat");
        };
        assert_eq!(plain_month.rule, Rule::Interval(1, Unit::Month));
        let When::Every(plain_monthly) = parse_when_with_minutes("monthly").unwrap() else {
            panic!("expected repeat");
        };
        assert_eq!(plain_monthly.rule, Rule::Interval(1, Unit::Month));

        // Round-trip through describe_repeat -> parse_repeat -> repeat_for_display.
        let When::Every(fifteenth) =
            parse_when_with_minutes("every month on the 15th at 14:30 CET").unwrap()
        else {
            panic!("expected repeat");
        };
        assert_eq!(fifteenth.rule, Rule::Monthly(15));
        assert_eq!(fifteenth.zone, Some(Tz::Europe__Paris));
        let saved = describe_repeat(&fifteenth, Tz::UTC);
        assert_eq!(saved, "every month on the 15th at 14:30 Europe/Paris");
        assert_eq!(parse_repeat(&saved), Some(fifteenth));
        assert_eq!(
            repeat_for_display(&saved, Tz::Europe__Paris),
            "every month on the 15th at 14:30"
        );
        assert_eq!(
            repeat_for_display(&saved, Tz::UTC),
            "every month on the 15th at 14:30 in Europe/Paris"
        );
        assert!(check_min_interval(&fifteenth, 60).is_ok());

        // Resolving and advancing across month boundaries.
        let When::Every(first) = parse_when("every month on the 1st at 9:00").unwrap() else {
            panic!("expected repeat");
        };
        // Before 9:00 on the 1st -> same day at 9:00.
        assert_eq!(
            next_repeat(&first, utc(2026, 3, 1, 8, 59), Tz::UTC).unwrap(),
            utc(2026, 3, 1, 9, 0)
        );
        // At/after 9:00 on the 1st -> next month's 1st at 9:00.
        assert_eq!(
            next_repeat(&first, utc(2026, 3, 1, 9, 0), Tz::UTC).unwrap(),
            utc(2026, 4, 1, 9, 0)
        );
        // Mid-month -> next month's 1st at 9:00.
        assert_eq!(
            next_repeat(&first, utc(2026, 12, 14, 19, 55), Tz::UTC).unwrap(),
            utc(2027, 1, 1, 9, 0)
        );

        // 31st skips months that don't have 31 days (e.g. Feb -> Mar, Apr -> May).
        let When::Every(thirty_first) = parse_when("every month on the 31st at 12:00").unwrap()
        else {
            panic!("expected repeat");
        };
        assert_eq!(
            next_repeat(&thirty_first, utc(2026, 1, 31, 12, 0), Tz::UTC).unwrap(),
            utc(2026, 3, 31, 12, 0)
        );
        assert_eq!(
            next_repeat(&thirty_first, utc(2026, 3, 31, 12, 0), Tz::UTC).unwrap(),
            utc(2026, 5, 31, 12, 0)
        );

        // Also works in reminder text ("every month on the 1st at 9:00 pay rent").
        let rem = parse_reminder("every month on the 1st at 9:00 pay rent").unwrap();
        assert_eq!(rem.message, "pay rent");
        assert!(matches!(
            rem.when,
            When::Every(Repeat {
                rule: Rule::Monthly(1),
                ..
            })
        ));

        // Bare ordinal followed by a message or day_part still works as Rule::Monthly.
        let rem_bare = parse_reminder("every 1st pay rent").unwrap();
        assert_eq!(rem_bare.message, "pay rent");
        assert!(matches!(
            rem_bare.when,
            When::Every(Repeat {
                rule: Rule::Monthly(1),
                ..
            })
        ));
        let rem_morning = parse_reminder("every 1st morning pay rent").unwrap();
        assert_eq!(rem_morning.message, "pay rent");
        assert!(matches!(
            rem_morning.when,
            When::Every(Repeat {
                rule: Rule::Monthly(1),
                time: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn monthly_and_interval_edge_cases_are_rejected() {
        // Bare ordinals followed by weekdays, time units, or month names must NOT be misparsed
        // as `Rule::Monthly(day)`.
        for bad in [
            "every 2nd tuesday standup",
            "every 3rd fri deploy",
            "every 2nd weekday review",
            "every 2nd weekend clean",
            "every 2nd week clean",
            "every 3rd day water plants",
            "every 2nd month audit",
            "every 1st of april prank",
            "every 1st april prank",
            "every 1st of the year renew",
            "every month on the 2nd tuesday standup",
            "monthly on the 2nd tuesday standup",
        ] {
            assert!(
                parse_reminder(bad).is_err(),
                "{bad:?} must not parse as a reminder"
            );
            assert!(
                parse_when_with_minutes(bad).is_err(),
                "{bad:?} must not parse as a schedule"
            );
        }

        // Also rejected when passed without trailing message to `parse_when` / `parse_when_with_minutes`.
        for bad_when in [
            "every 2nd tuesday",
            "every 2nd week",
            "every 1st of april",
            "every month on the 2nd tuesday",
        ] {
            assert!(
                parse_when(bad_when).is_err(),
                "{bad_when:?} must fail parse_when"
            );
            assert!(
                parse_when_with_minutes(bad_when).is_err(),
                "{bad_when:?} must fail parse_when_with_minutes"
            );
        }

        // Interval repeats with a clock time but no calendar day must be refused with a hint
        // instead of stuffing "at 9:00" into the reminder message.
        let err_month = parse_reminder("every month at 9:00 pay rent").unwrap_err();
        assert!(
            err_month.contains("every month on the 1st at 9:00"),
            "{err_month}"
        );
        let err_month_when = parse_when_with_minutes("every month at 9:00").unwrap_err();
        assert!(
            err_month_when.contains("every month on the 1st at 9:00"),
            "{err_month_when}"
        );
        let err_monthly = parse_reminder("monthly at 9:00 pay rent").unwrap_err();
        assert!(
            err_monthly.contains("every month on the 1st at 9:00"),
            "{err_monthly}"
        );

        let err_week = parse_reminder("every week at 10:00 report").unwrap_err();
        assert!(err_week.contains("every monday at 10:00"), "{err_week}");
        let err_week_when = parse_when_with_minutes("every week at 10:00").unwrap_err();
        assert!(
            err_week_when.contains("every monday at 10:00"),
            "{err_week_when}"
        );
        let err_2w = parse_reminder("every 2 weeks at 9:00 standup").unwrap_err();
        assert!(err_2w.contains("every monday at 10:00"), "{err_2w}");
    }
}
