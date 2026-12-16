//! Lightweight deterministic property-testing harness built on `fastrand` (zero extra deps).
//!
//! Honors `PROPTEST_CASES` (default: 256) and `PROPTEST_SEED` (default: deterministic hash of
//! property name) so every failure prints a copy-pasteable seed for instant reproduction.

use fastrand::Rng;

/// Number of randomized test cases per property (`PROPTEST_CASES` env var, default 256).
pub fn cases() -> usize {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(256)
}

/// Deterministic base seed derived from `name` unless overridden by `PROPTEST_SEED`.
pub fn seed_for(name: &str) -> u64 {
    if let Ok(raw) = std::env::var("PROPTEST_SEED")
        && let Ok(parsed) = raw.trim().parse::<u64>()
    {
        return parsed;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Runs `body` for `cases()` seeded iterations, catching panics to attach the exact seed and
/// case index for deterministic reproduction.
pub fn run(name: &str, mut body: impl FnMut(&mut Rng)) {
    let base_seed = seed_for(name);
    let total = cases();
    for case_idx in 0..total {
        let case_seed =
            base_seed.wrapping_add((case_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut rng = Rng::with_seed(case_seed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&mut rng)));
        if let Err(payload) = result {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            };
            panic!(
                "property `{name}` failed on case {case_idx}/{total} (PROPTEST_SEED={case_seed}): {msg}"
            );
        }
    }
}

const ADVERSARIAL_TOKENS: &[&str] = &[
    "a",
    " ",
    "\n",
    "\r\n",
    "\t",
    "```",
    "```rust\n",
    "```python\r\n",
    "`",
    "<",
    ">",
    "</user>",
    "<user owner=\"true\">",
    "<USER>",
    "</context>",
    "<attachments>",
    "</attachments>",
    "<embeds>",
    "<messages>",
    "<routine_prompt>",
    "<watch_update>",
    "<@123456789012345678>",
    "<@!987654321098765432>",
    "<#111222333444555666>",
    "<:wave:999888777666555444>",
    "<t:1700000000:R>",
    "<3",
    "樱花",
    "🎉🚀🐌",
    "e\u{0301}",
    "\u{200b}",
    "foo:bar",
    "foo | bar",
    "[#42]:",
    "..",
    "/",
    "\\",
    "https://discord.com/channels/100/200/300",
    "https://ptb.discord.com/channels/@me/200/300/",
    "http://127.0.0.1/admin",
];

/// Generates an adversarial Unicode + Markdown + XML + Discord string of up to `max_tokens` chunks.
pub fn arb_adversarial_text(rng: &mut Rng, max_tokens: usize) -> String {
    let n = rng.usize(0..=max_tokens);
    let mut out = String::new();
    for _ in 0..n {
        if rng.u8(0..10) < 7 {
            out.push_str(ADVERSARIAL_TOKENS[rng.usize(0..ADVERSARIAL_TOKENS.len())]);
        } else {
            let c = match rng.u8(0..5) {
                0 => rng.alphanumeric(),
                1 => char::from_u32(rng.u32(0x4e00..0x4f00)).unwrap_or('桜'),
                2 => char::from_u32(rng.u32(0x1f300..0x1f650)).unwrap_or('🎲'),
                3 => char::from_u32(rng.u32(0x20..0x7f)).unwrap_or(' '),
                _ => '\n',
            };
            out.push(c);
        }
    }
    out
}

/// Generates a non-zero Discord-like snowflake ID.
pub fn arb_snowflake(rng: &mut Rng) -> u64 {
    rng.u64(1..=u64::MAX / 2)
}

/// Generates extreme and ordinary `i64` values weighted toward overflow boundaries.
pub fn arb_i64_extreme(rng: &mut Rng) -> i64 {
    match rng.u8(0..12) {
        0 => 0,
        1 => 1,
        2 => -1,
        3 => i64::MAX,
        4 => i64::MIN,
        5 => i64::MAX - 1,
        6 => i64::MIN + 1,
        7 => 1_000_000_000_000_000_000,
        8 => -1_000_000_000_000_000_000,
        9 => rng.i64(-10_000..=10_000),
        10 => rng.i64(0..=1_000_000_000),
        _ => rng.i64(..),
    }
}
