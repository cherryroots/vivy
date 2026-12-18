//! What a Gemini interaction costs, from its token counts, at Google's list prices.
//!
//! Prices: <https://ai.google.dev/gemini-api/docs/pricing>, Standard tier, checked there on
//! 2026-11-21 (Cherry's screenshots; the sandbox can't reach the page). Carbon has a launch
//! price until the end of November 2026 and costs twice as much from December. Thinking
//! tokens cost as much as output. Google Search costs $14 per 1000 searches, but the first 5000 a month are free; the estimate counts every search, so it
//! runs a little high when there are few. The flex tier (`service_tier: "flex"`, for jobs
//! that can wait) costs half on every token. Google keeps no Admin API for the bill, so the
//! estimate is all there is.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;

use crate::ai::spend::Used;

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Prices {
    input: f64,
    cache_read: f64,
    output: f64,
}

const fn prices(input: f64, cache_read: f64, output: f64) -> Prices {
    Prices {
        input,
        cache_read,
        output,
    }
}

/// Gemini 4 Neon.
const NEON: Prices = prices(3.0, 0.15, 15.0);
/// Gemini Helium (and its predecessor Gemini 4 Hydrogen), the cheap model.
const HELIUM: Prices = prices(1.5, 0.075, 7.5);
/// Gemini 4 Carbon until 2026-11-30, and from [`CARBON_PRICE_RISE`]. Argon's own price
/// wasn't checked; it's priced like Carbon.
const CARBON_LAUNCH: Prices = prices(2.0, 0.10, 10.0);
const CARBON: Prices = prices(4.0, 0.20, 20.0);
const CARBON_PRICE_RISE: NaiveDate = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();

/// Each Google Search costs this, on top of the tokens its results add.
const GOOGLE_SEARCH: f64 = 14.0 / 1000.0;

fn per_token(count: u64, price: f64) -> f64 {
    count as f64 * price / 1_000_000.0
}

/// The prices of `model` on `now`'s date. A model this doesn't know (Argon too) is priced like Carbon.
fn prices_for(model: &str, now: DateTime<Utc>) -> Prices {
    if model.starts_with("gemini-4-neon") {
        NEON
    } else if model.starts_with("gemini-helium") || model.starts_with("gemini-4-hydrogen") {
        HELIUM
    } else if now.date_naive() < CARBON_PRICE_RISE {
        CARBON_LAUNCH
    } else {
        CARBON
    }
}

/// What one finished interaction cost, from its `usage` and the steps it took (for the
/// searches). `flex` when the flex tier answered it: its tokens cost half.
pub fn cost(model: &str, usage: &Value, steps: &[Value], flex: bool, now: DateTime<Utc>) -> Used {
    let get = |key: &str| usage[key].as_u64().unwrap_or(0);
    // Pages read with URL context and the like count as input too.
    let input = get("total_input_tokens") + get("total_tool_use_tokens");
    let cached = get("total_cached_tokens").min(input);
    let output = get("total_output_tokens") + get("total_thought_tokens");
    let searches = steps
        .iter()
        .filter(|step| step["type"] == "google_search_call")
        .count();
    let p = prices_for(model, now);
    let tokens = per_token(input - cached, p.input)
        + per_token(cached, p.cache_read)
        + per_token(output, p.output);
    let usd = if flex { tokens / 2.0 } else { tokens } + searches as f64 * GOOGLE_SEARCH;
    Used {
        usd,
        input: input - cached,
        cache_read: cached,
        cache_write: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prices_an_interaction() {
        let usage = json!({
            "total_input_tokens": 1_000_000,
            "total_cached_tokens": 400_000,
            "total_tool_use_tokens": 0,
            "total_output_tokens": 50_000,
            "total_thought_tokens": 50_000,
        });
        let steps = [
            json!({"type": "google_search_call"}),
            json!({"type": "thought"}),
        ];
        let october = "2026-10-14T12:00:00Z".parse().unwrap();
        let used = cost("gemini-4-carbon", &usage, &steps, false, october);
        // 600k × $2 + 400k × $0.10 + 100k × $10, plus one search.
        assert!((used.usd - (1.2 + 0.04 + 1.0 + 0.014)).abs() < 1e-9);
        assert_eq!((used.input, used.cache_read), (600_000, 400_000));

        // Twice as much from December.
        let december = "2026-12-01T00:00:00Z".parse().unwrap();
        let used = cost("gemini-4-carbon", &usage, &[], false, december);
        assert!((used.usd - (2.4 + 0.08 + 2.0)).abs() < 1e-9);

        // Neon has one price: 600k × $3 + 400k × $0.15 + 100k × $15.
        let used = cost("gemini-4-neon", &usage, &[], false, december);
        assert!((used.usd - (1.8 + 0.06 + 1.5)).abs() < 1e-9);

        // Helium (and predecessor Hydrogen) is half of Neon.
        let used = cost("gemini-helium", &usage, &[], false, december);
        assert!((used.usd - (0.9 + 0.03 + 0.75)).abs() < 1e-9);
        let used_legacy = cost("gemini-4-hydrogen", &usage, &[], false, december);
        assert!((used_legacy.usd - used.usd).abs() < 1e-9);

        // The flex tier halves the tokens, not the searches.
        let used = cost("gemini-4-neon", &usage, &steps, true, december);
        assert!((used.usd - ((1.8 + 0.06 + 1.5) / 2.0 + 0.014)).abs() < 1e-9);
    }
}
