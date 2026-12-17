//! Optional Sentry / GlitchTip telemetry with strict secret scrubbing.
//!
//! Kept self-contained (zero `crate::core`, `crate::features`, or `crate::util::env_key`
//! imports) so `vivy`, `vivy-sandboxd`, and `vivy-agyd` can share this module directly.
//!
//! When `SENTRY_DSN` is unset or empty, [`init_sentry`] and [`sentry_layer`] return `None`
//! without spawning threads, opening sockets, or allocating a Sentry client.

#![allow(dead_code)]

use std::fmt;
use std::io::IsTerminal as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sentry::protocol::{Context, Event, Value};
use tracing::Subscriber;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, FormattedFields};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

const FLUSH_TIMEOUT: Duration = Duration::from_secs(3);

static ENABLED: AtomicBool = AtomicBool::new(false);
static TRACES_ENABLED: AtomicBool = AtomicBool::new(false);

const SECRET_ENV_VARS: &[&str] = &[
    "DISCORD_TOKEN",
    "SENTRY_DSN",
    "VIVY_AGY_TOKEN",
    "VIVY_MUJOCO_REMOTE_TOKEN",
    "VIVY_SANDBOX_HTTP_TOKEN",
    "GEMINI_API_KEY",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_ADMIN_KEY",
    "VIVY_ANTHROPIC_API_KEY",
    "OPENAI_TOKEN",
    "OPENAI_API_KEY",
    "OPENAI_ADMIN_KEY",
    "ELEVENLABS_API_KEY",
    "TINYFISH_API_KEY",
];

/// RAII guard returned by [`init_sentry`]; flushes pending Sentry events on drop.
pub struct SentryGuard(Option<sentry::ClientInitGuard>);

impl SentryGuard {
    /// Explicitly flushes queued Sentry events, waiting up to `timeout`.
    pub fn flush(&self, timeout: Duration) {
        if let Some(guard) = &self.0 {
            guard.flush(Some(timeout));
        }
    }
}

impl Drop for SentryGuard {
    fn drop(&mut self) {
        self.flush(FLUSH_TIMEOUT);
        ENABLED.store(false, Ordering::Relaxed);
        TRACES_ENABLED.store(false, Ordering::Relaxed);
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_traces_sample_rate() -> f32 {
    env_non_empty("SENTRY_TRACES_SAMPLE_RATE")
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|r| r.is_finite())
        .map(|r| r.clamp(0.0, 1.0))
        .unwrap_or(0.0)
}

/// Initializes Sentry if `SENTRY_DSN` is set and non-empty.
///
/// Returns `None` with zero threads, sockets, or client allocations when `SENTRY_DSN` is
/// unset or empty (or cannot be parsed as a valid DSN).
pub fn init_sentry(service_name: &'static str) -> Option<SentryGuard> {
    let dsn_raw = env_non_empty("SENTRY_DSN")?;
    let dsn: sentry::types::Dsn = match dsn_raw.parse() {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("SENTRY_DSN is invalid and telemetry will stay disabled ({err})");
            return None;
        }
    };

    let environment = env_non_empty("SENTRY_ENVIRONMENT").unwrap_or_else(|| "production".into());
    let traces_sample_rate = parse_traces_sample_rate();
    let release = format!("{service_name}@{}", env!("CARGO_PKG_VERSION"));

    let guard = sentry::init(sentry::ClientOptions {
        dsn: Some(dsn),
        release: Some(release.into()),
        environment: Some(environment.into()),
        traces_sample_rate,
        send_default_pii: false,
        attach_stacktrace: true,
        shutdown_timeout: FLUSH_TIMEOUT,
        before_send: Some(Arc::new(|mut event| {
            scrub_event(&mut event);
            Some(event)
        })),
        ..Default::default()
    });

    if !guard.is_enabled() {
        return None;
    }

    TRACES_ENABLED.store(traces_sample_rate > 0.0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    Some(SentryGuard(Some(guard)))
}

/// Returns a `tracing` layer that forwards `ERROR` events to Sentry and records `WARN`/`INFO`
/// events as breadcrumbs, or `None` when Sentry is disabled.
pub fn sentry_layer<S>() -> Option<impl tracing_subscriber::Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    Some(
        sentry_tracing::layer()
            .event_filter(|md| match *md.level() {
                tracing::Level::ERROR => sentry_tracing::EventFilter::Event,
                tracing::Level::WARN | tracing::Level::INFO => {
                    sentry_tracing::EventFilter::Breadcrumb
                }
                tracing::Level::DEBUG | tracing::Level::TRACE => {
                    sentry_tracing::EventFilter::Ignore
                }
            })
            .span_filter(|md| {
                TRACES_ENABLED.load(Ordering::Relaxed)
                    && matches!(
                        *md.level(),
                        tracing::Level::ERROR | tracing::Level::WARN | tracing::Level::INFO
                    )
            }),
    )
}

/// Initializes stdout `tracing` for standalone daemons (`vivy-sandboxd`, `vivy-agyd`) with
/// `LOG_FORMAT=json`, systemd `<N>` syslog priority prefixes when writing to `journald`,
/// optional [`sentry_layer`], and a chained panic hook.
pub fn init_daemon_tracing() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let output = if env_non_empty("LOG_FORMAT").is_some_and(|f| f == "json") {
        tracing_subscriber::fmt::layer()
            .json()
            .with_writer(std::io::stdout)
            .boxed()
    } else if stdout_is_journal() {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stdout)
            .with_ansi(false)
            .event_format(JournalFormat)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(std::io::stdout)
            .with_ansi(std::io::stdout().is_terminal())
            .boxed()
    };

    let _ = tracing_subscriber::registry()
        .with(output.with_filter(env_filter))
        .with(sentry_layer())
        .try_init();

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(no message)");
        tracing::error!(target: "panic", "panicked{location}: {payload}");
        prev_hook(info);
    }));
}

#[cfg(unix)]
fn stdout_is_journal() -> bool {
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::MetadataExt as _;

    let Ok(stream) = std::env::var("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(stdout) = std::io::stdout().as_fd().try_clone_to_owned() else {
        return false;
    };
    std::fs::File::from(stdout).metadata().is_ok_and(|meta| {
        stream.split_once(':') == Some((&meta.dev().to_string(), &meta.ino().to_string()))
    })
}

#[cfg(not(unix))]
fn stdout_is_journal() -> bool {
    false
}

fn syslog_priority(level: tracing::Level) -> u8 {
    match level {
        tracing::Level::ERROR => 3,
        tracing::Level::WARN => 4,
        tracing::Level::INFO => 6,
        tracing::Level::DEBUG | tracing::Level::TRACE => 7,
    }
}

struct JournalFormat;

impl<S, N> FormatEvent<S, N> for JournalFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        write!(
            writer,
            "<{}>{}",
            syslog_priority(*meta.level()),
            meta.target()
        )?;
        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                write!(writer, " {}", span.name())?;
                if let Some(fields) = span.extensions().get::<FormattedFields<N>>()
                    && !fields.is_empty()
                {
                    write!(writer, "{{{fields}}}")?;
                }
            }
        }
        write!(writer, ": ")?;
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Scrubs secrets, tokens, API keys, DSNs, and URL credentials from `input`.
pub fn scrub_secrets(input: &str) -> String {
    let literals = collect_secret_literals();
    scrub_secrets_with_literals(input, &literals)
}

fn collect_secret_literals() -> Vec<String> {
    let mut literals: Vec<String> = SECRET_ENV_VARS
        .iter()
        .filter_map(|name| env_non_empty(name))
        .filter(|val| val.len() >= 6)
        .collect();
    // Replace longest literals first so shorter substrings never shadow full values.
    literals.sort_by_key(|b| std::cmp::Reverse(b.len()));
    literals.dedup();
    literals
}

fn scrub_secrets_with_literals(input: &str, literals: &[String]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = input.to_string();
    for secret in literals {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[REDACTED]");
        }
    }
    out = redact_url_userinfo(&out);
    out = redact_auth_schemes(&out);
    out = redact_key_prefixes(&out);
    out = redact_discord_tokens(&out);
    out
}

fn redact_url_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if let Some(rel) = s[i..].find("://") {
            let after_scheme = i + rel + 3;
            let mut j = after_scheme;
            let mut at_pos = None;
            while j < bytes.len() {
                let b = bytes[j];
                if b == b'@' {
                    at_pos = Some(j);
                    break;
                }
                if b.is_ascii_whitespace()
                    || matches!(b, b'/' | b'?' | b'#' | b'<' | b'>' | b'"' | b'\'')
                {
                    break;
                }
                j += 1;
            }
            if let Some(at) = at_pos
                && at > after_scheme
            {
                out.push_str(&s[i..after_scheme]);
                out.push_str("[REDACTED]@");
                i = at + 1;
                continue;
            }
            out.push_str(&s[i..after_scheme]);
            i = after_scheme;
        } else {
            out.push_str(&s[i..]);
            break;
        }
    }
    out
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_')
}

fn redact_auth_schemes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_word_boundary_before(bytes, i) {
            if bytes[i..].len() > 6 && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer") {
                let mut start = i + 6;
                while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
                    start += 1;
                }
                if start > i + 6 {
                    let mut end = start;
                    while end < bytes.len()
                        && !bytes[end].is_ascii_whitespace()
                        && !matches!(bytes[end], b'"' | b'\'' | b',' | b';' | b')' | b'>' | b']')
                    {
                        end += 1;
                    }
                    if end - start >= 4 {
                        out.push_str(&s[i..start]);
                        out.push_str("[REDACTED]");
                        i = end;
                        continue;
                    }
                }
            } else if bytes[i..].len() > 3 && bytes[i..i + 3].eq_ignore_ascii_case(b"bot") {
                let mut start = i + 3;
                while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
                    start += 1;
                }
                if start > i + 3 {
                    let mut end = start;
                    let mut has_dot = false;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || matches!(bytes[end], b'.' | b'_' | b'-'))
                    {
                        if bytes[end] == b'.' {
                            has_dot = true;
                        }
                        end += 1;
                    }
                    let tok_len = end - start;
                    if tok_len >= 16 || (tok_len >= 10 && has_dot) {
                        out.push_str(&s[i..start]);
                        out.push_str("[REDACTED]");
                        i = end;
                        continue;
                    }
                }
            }
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_key_prefixes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_word_boundary_before(bytes, i) {
            if bytes[i..].starts_with(b"sk-") {
                let mut end = i + 3;
                while end < bytes.len() && is_key_char(bytes[end]) {
                    end += 1;
                }
                if end - i >= 16 {
                    out.push_str("[REDACTED_KEY]");
                    i = end;
                    continue;
                }
            } else if bytes[i..].starts_with(b"AIza") {
                let mut end = i + 4;
                while end < bytes.len() && is_key_char(bytes[end]) {
                    end += 1;
                }
                if end - i >= 20 {
                    out.push_str("[REDACTED_KEY]");
                    i = end;
                    continue;
                }
            }
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_discord_token(seg: &str) -> bool {
    let mut parts = seg.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let ok_seg = |p: &str, min_len: usize| {
        p.len() >= min_len
            && p.bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'-')
    };
    ok_seg(a, 18) && ok_seg(b, 4) && ok_seg(c, 20)
}

fn redact_discord_tokens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_key_char(bytes[i]) {
            let mut end = i;
            while end < bytes.len() && (is_key_char(bytes[end]) || bytes[end] == b'.') {
                end += 1;
            }
            let candidate = &s[i..end];
            if is_discord_token(candidate) {
                out.push_str("[REDACTED_TOKEN]");
                i = end;
                continue;
            }
            out.push_str(candidate);
            i = end;
        } else {
            let Some(ch) = s[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_value_with_literals(val: &mut Value, literals: &[String]) {
    match val {
        Value::String(s) => *s = scrub_secrets_with_literals(s, literals),
        Value::Array(arr) => {
            for item in arr {
                scrub_value_with_literals(item, literals);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                scrub_value_with_literals(v, literals);
            }
        }
        _ => {}
    }
}

/// Scrubs secrets across all text, exception, breadcrumb, tag, extra, user, request, and
/// context fields of a Sentry [`Event`].
pub fn scrub_event(event: &mut Event<'_>) {
    let literals = collect_secret_literals();
    scrub_event_with_literals(event, &literals);
}

fn scrub_event_with_literals(event: &mut Event<'_>, literals: &[String]) {
    if let Some(msg) = &mut event.message {
        *msg = scrub_secrets_with_literals(msg, literals);
    }
    if let Some(culprit) = &mut event.culprit {
        *culprit = scrub_secrets_with_literals(culprit, literals);
    }
    if let Some(tx) = &mut event.transaction {
        *tx = scrub_secrets_with_literals(tx, literals);
    }
    if let Some(entry) = &mut event.logentry {
        entry.message = scrub_secrets_with_literals(&entry.message, literals);
        for param in &mut entry.params {
            scrub_value_with_literals(param, literals);
        }
    }
    for exc in &mut event.exception.values {
        if let Some(val) = &mut exc.value {
            *val = scrub_secrets_with_literals(val, literals);
        }
    }
    for bc in &mut event.breadcrumbs.values {
        if let Some(msg) = &mut bc.message {
            *msg = scrub_secrets_with_literals(msg, literals);
        }
        for val in bc.data.values_mut() {
            scrub_value_with_literals(val, literals);
        }
    }
    for val in event.extra.values_mut() {
        scrub_value_with_literals(val, literals);
    }
    for val in event.tags.values_mut() {
        *val = scrub_secrets_with_literals(val, literals);
    }
    for ctx in event.contexts.values_mut() {
        match ctx {
            Context::Other(map) => {
                for val in map.values_mut() {
                    scrub_value_with_literals(val, literals);
                }
            }
            Context::Trace(trace) => {
                if let Some(desc) = &mut trace.description {
                    *desc = scrub_secrets_with_literals(desc, literals);
                }
                for val in trace.data.values_mut() {
                    scrub_value_with_literals(val, literals);
                }
            }
            _ => {}
        }
    }
    if let Some(user) = &mut event.user {
        if let Some(id) = &mut user.id {
            *id = scrub_secrets_with_literals(id, literals);
        }
        if let Some(username) = &mut user.username {
            *username = scrub_secrets_with_literals(username, literals);
        }
        if let Some(email) = &mut user.email {
            *email = scrub_secrets_with_literals(email, literals);
        }
        for val in user.other.values_mut() {
            scrub_value_with_literals(val, literals);
        }
    }
    if let Some(req) = &mut event.request {
        if let Some(url) = &mut req.url {
            let scrubbed = scrub_secrets_with_literals(url.as_str(), literals);
            if scrubbed != url.as_str() {
                *url = scrubbed.parse().unwrap_or_else(|_| {
                    "https://redacted.invalid/"
                        .parse()
                        .expect("valid fallback URL")
                });
            }
        }
        if let Some(qs) = &mut req.query_string {
            *qs = scrub_secrets_with_literals(qs, literals);
        }
        if let Some(data) = &mut req.data {
            *data = scrub_secrets_with_literals(data, literals);
        }
        if let Some(cookies) = &mut req.cookies {
            *cookies = scrub_secrets_with_literals(cookies, literals);
        }
        for val in req.headers.values_mut() {
            *val = scrub_secrets_with_literals(val, literals);
        }
        for val in req.env.values_mut() {
            *val = scrub_secrets_with_literals(val, literals);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentry::protocol::{Breadcrumb, Exception, LogEntry, Map, Values};

    #[test]
    fn empty_or_unset_sentry_dsn_returns_none() {
        // Guard against environment pollution if tests run concurrently.
        let prev = std::env::var_os("SENTRY_DSN");
        // SAFETY: serialized via test expectation; restores previous value cleanly if any.
        unsafe {
            std::env::set_var("SENTRY_DSN", "");
        }
        let guard = init_sentry("vivy-test");
        assert!(guard.is_none());
        assert!(!ENABLED.load(Ordering::Relaxed));

        unsafe {
            match prev {
                Some(v) => std::env::set_var("SENTRY_DSN", v),
                None => std::env::remove_var("SENTRY_DSN"),
            }
        }
    }

    #[test]
    fn scrub_secrets_redacts_tokens_keys_dsn_and_url_userinfo() {
        let literals = vec!["my-super-literal-secret-999".to_string()];
        // Assemble synthetic Discord-shaped test tokens at runtime so static secret scanners
        // do not false-positive on test fixtures.
        let fake_discord_id = "MTIzNDU2Nzg5MDEyMzQ1Njc4";
        let fake_bot_tok = format!(
            "{fake_discord_id}.{}.{}",
            "GhIJKL", "abcdefghijklmnopqrstuvwxyz0123"
        );
        let fake_raw_tok = format!(
            "{fake_discord_id}.{}.{}",
            "AbCdEf", "abcdefghijklmnopqrstuvwxyz012345"
        );
        let sample = format!(
            "auth=Bearer tok_1234567890abcd; \
             hdr=Bot {fake_bot_tok}; \
             openai=sk-proj-abcdefghijklmnopqrstuvwxyz123456; \
             claude=sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456; \
             gemini=AIzaSyDummyKeyValueForRedactionTest12345; \
             proxy=http://job:secretproxy99@172.30.0.1:3128/path; \
             dsn=https://abcdef1234567890@o12345.ingest.sentry.io/67890; \
             discord={fake_raw_tok}; \
             env=my-super-literal-secret-999"
        );
        let scrubbed = scrub_secrets_with_literals(&sample, &literals);
        for leaked in [
            "tok_1234567890abcd",
            "sk-proj-",
            "sk-ant-api03-",
            "AIzaSyDummy",
            "secretproxy99",
            "abcdef1234567890",
            fake_discord_id,
            "my-super-literal-secret-999",
        ] {
            assert!(
                !scrubbed.contains(leaked),
                "expected {leaked:?} redacted, got: {scrubbed}"
            );
        }
        assert!(scrubbed.contains("Bearer [REDACTED]"));
        assert!(scrubbed.contains("Bot [REDACTED]"));
        assert!(scrubbed.contains("http://[REDACTED]@172.30.0.1:3128/path"));
        assert!(scrubbed.contains("https://[REDACTED]@o12345.ingest.sentry.io/67890"));
    }

    #[test]
    fn scrub_secrets_preserves_benign_text() {
        let benign = "Bot Status ready (filament · h264_amf) · 12.3 ms · task-id=abc_123";
        assert_eq!(scrub_secrets_with_literals(benign, &[]), benign);
    }

    #[test]
    fn scrub_event_redacts_all_event_surfaces() {
        let mut extra = Map::new();
        extra.insert(
            "url".into(),
            Value::String("http://job:proxysecret@172.30.0.1:3128".into()),
        );
        let mut tags = Map::new();
        tags.insert("auth".into(), "Bearer secret-token-xyz".into());

        let mut ctx_map = Map::new();
        ctx_map.insert(
            "key".into(),
            Value::String("AIzaSyDummyKeyValueForRedactionTest12345".into()),
        );
        let mut contexts = Map::new();
        contexts.insert("Tracing Fields".into(), Context::Other(ctx_map));

        let mut bc_data = Map::new();
        bc_data.insert(
            "hdr".into(),
            Value::String("sk-ant-api03-secretvalue123456".into()),
        );

        let mut event = Event {
            message: Some("failed with Bearer abcdef123456".into()),
            logentry: Some(LogEntry {
                message: "dsn https://publickey123@sentry.io/1".into(),
                params: vec![Value::String("Bearer paramsecret".into())],
            }),
            exception: Values::from(vec![Exception {
                value: Some("err sk-proj-1234567890abcdef".into()),
                ..Default::default()
            }]),
            breadcrumbs: Values::from(vec![Breadcrumb {
                message: Some("sent to http://user:pass@example.com".into()),
                data: bc_data,
                ..Default::default()
            }]),
            extra,
            tags,
            contexts,
            ..Default::default()
        };

        scrub_event(&mut event);

        assert!(!event.message.as_deref().unwrap().contains("abcdef123456"));
        assert!(
            !event
                .logentry
                .as_ref()
                .unwrap()
                .message
                .contains("publickey123")
        );
        assert!(
            !event.exception.values[0]
                .value
                .as_deref()
                .unwrap()
                .contains("sk-proj-")
        );
        assert!(
            !event.breadcrumbs.values[0]
                .message
                .as_deref()
                .unwrap()
                .contains("pass@")
        );
        assert!(
            !event.breadcrumbs.values[0].data["hdr"]
                .as_str()
                .unwrap()
                .contains("sk-ant-")
        );
        assert!(!event.extra["url"].as_str().unwrap().contains("proxysecret"));
        assert!(!event.tags["auth"].contains("secret-token-xyz"));
        if let Context::Other(m) = &event.contexts["Tracing Fields"] {
            assert!(!m["key"].as_str().unwrap().contains("AIza"));
        } else {
            panic!("expected Context::Other");
        }
    }

    #[test]
    fn journal_format_prepends_syslog_priority_prefixes() {
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = Buf::default();
        let writer = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .event_format(JournalFormat)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(sub, || {
            let span = tracing::info_span!("sandbox_run", req_id = "deadbeef");
            let _g = span.enter();
            tracing::warn!(target: "vivy_sandboxd", "worker warning");
        });
        let rendered = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            rendered.starts_with("<4>vivy_sandboxd sandbox_run{req_id=\"deadbeef\"}"),
            "{rendered}"
        );
        assert!(rendered.contains("worker warning"), "{rendered}");
    }

    #[test]
    fn redact_auth_schemes_handles_multiple_spaces_and_tabs() {
        let sample = concat!(
            "Authorization: Bearer  tok_1234567890abcdef | ",
            "Authorization: Bearer\ttok_1234567890abcdef | ",
            "Authorization: Bot  opaque_tok_123456 | ",
            "Authorization: Bot\topaque_tok_123456"
        );
        let scrubbed = scrub_secrets_with_literals(sample, &[]);
        assert!(!scrubbed.contains("tok_1234567890abcdef"), "{scrubbed}");
        assert!(!scrubbed.contains("opaque_tok_123456"), "{scrubbed}");
        assert!(scrubbed.contains("Bearer  [REDACTED]"), "{scrubbed}");
        assert!(scrubbed.contains("Bearer\t[REDACTED]"), "{scrubbed}");
        assert!(scrubbed.contains("Bot  [REDACTED]"), "{scrubbed}");
        assert!(scrubbed.contains("Bot\t[REDACTED]"), "{scrubbed}");
    }

    #[test]
    fn scrub_event_never_preserves_literal_dsn_url_and_scrubs_user() {
        use sentry::protocol::{Request, User};

        let dsn = "https://abc123def@o123.ingest.sentry.io/456";
        let mut user_other = Map::new();
        user_other.insert(
            "token".into(),
            Value::String("Bearer  user_secret_123456".into()),
        );

        let mut event = Event {
            request: Some(Request {
                url: Some(dsn.parse().unwrap()),
                ..Default::default()
            }),
            user: Some(User {
                id: Some("sk-proj-abcdefghijklmnopqrstuvwxyz123456".into()),
                username: Some("Bearer\tuser_tok_987654".into()),
                email: Some("AIzaSyDummyKeyValueForRedactionTest12345@example.com".into()),
                other: user_other,
                ..Default::default()
            }),
            ..Default::default()
        };

        scrub_event_with_literals(&mut event, &[dsn.to_string()]);

        let url_str = event
            .request
            .as_ref()
            .unwrap()
            .url
            .as_ref()
            .unwrap()
            .as_str();
        assert!(!url_str.contains("abc123def"), "{url_str}");
        assert!(!url_str.contains("ingest.sentry.io"), "{url_str}");
        assert_eq!(url_str, "https://redacted.invalid/");

        let user = event.user.as_ref().unwrap();
        assert!(!user.id.as_deref().unwrap().contains("sk-proj-"));
        assert!(
            !user
                .username
                .as_deref()
                .unwrap()
                .contains("user_tok_987654")
        );
        assert!(!user.email.as_deref().unwrap().contains("AIzaSyDummy"));
        assert!(
            !user.other["token"]
                .as_str()
                .unwrap()
                .contains("user_secret_123456")
        );
    }
}
