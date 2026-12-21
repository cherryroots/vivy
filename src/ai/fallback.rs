//! Moving chat to a backup provider while the main one can't answer.
//!
//! `provider` under `[ai]` names the main provider and `fallback` the backup, so it works
//! either way round (Claude falling back to OpenAI, or OpenAI to Claude). When the main
//! provider fails because it's out of credit, chat uses the backup and tries the main one
//! again a day later (also when it hit the workspace's spending limit); when it fails
//! because it's down (server errors that kept happening through the retries, no connection
//! twice in a row, or a stream that stalled), it tries again an hour later. The first
//! answer that works on the main provider switches back. Both switches are logged as warnings, so they show in the log
//! channel.
//!
//! [`Watched`] wraps the main provider and reports every answer to the shared [`State`].
//! Callers pick a provider once per answer with [`super::Ai::chat`], so one answer never
//! changes provider halfway.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::{CachedMediaRef, ChatEvent, ChatProvider, ChatRequest, GeneratedFile, display_name};

/// Why the main provider can't answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outage {
    OutOfCredit,
    Down,
}

impl Outage {
    /// How long to stay on the backup before trying the main provider again.
    pub fn retry_after(self) -> TimeDelta {
        match self {
            Outage::OutOfCredit => TimeDelta::days(1),
            Outage::Down => TimeDelta::hours(1),
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Outage::OutOfCredit => "is out of credit",
            Outage::Down => "is down",
        }
    }
}

/// An error answer from a provider's API, kept whole so [`outage`] can read it.
#[derive(Debug)]
pub struct ApiError {
    pub provider: &'static str,
    pub status: reqwest::StatusCode,
    pub message: String,
}

impl ApiError {
    /// Whether this error means the provider can't answer anyone right now. Busy answers
    /// (429, 500s, 529) were already retried a couple of times before they got here.
    pub fn outage(&self) -> Option<Outage> {
        // Claude says "Your credit balance is too low"; OpenAI says "You exceeded your
        // current quota, please check your plan and billing details". A spending limit set
        // in Anthropic's Console ("You have reached your specified workspace API usage
        // limits. You will regain access on ...") counts the same: it lasts until a date,
        // and checking again a day later is often enough.
        let message = self.message.to_lowercase();
        let out_of_credit = if message.contains("api usage limits") {
            true
        } else if self.status.as_u16() == 429 {
            // A 429 is usually a rate limit, whose message can link to the billing page
            // too, so only the out-of-quota wording counts.
            message.contains("exceeded your current quota")
                || message.contains("insufficient_quota")
        } else {
            ["credit balance", "billing", "quota"]
                .iter()
                .any(|words| message.contains(words))
        };
        if out_of_credit {
            return Some(Outage::OutOfCredit);
        }
        match self.status.as_u16() {
            500 | 502 | 503 | 504 | 529 => Some(Outage::Down),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = display_name(self.provider);
        write!(f, "{name} answered {}: {}", self.status, self.message)
    }
}

impl std::error::Error for ApiError {}

/// How long to wait before trying once more when a provider couldn't be reached.
const RECONNECT_WAIT: Duration = Duration::from_secs(2);

/// Sends a request to a provider. When there's no connection at all, it waits a moment and
/// tries once more, so one dropped connection doesn't count as the provider being down.
/// Both providers send their requests through this.
pub async fn send(request: reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
    // A copy for trying again; only a streamed body can't be copied, and none is used.
    let again = request.try_clone();
    match request.send().await {
        Err(err) if err.is_connect() => {
            let Some(again) = again else {
                return Err(err);
            };
            warn!("couldn't connect ({err}), trying once more");
            tokio::time::sleep(RECONNECT_WAIT).await;
            again.send().await
        }
        result => result,
    }
}

/// Whether `err` means the provider can't answer anyone right now, rather than that this
/// one request was wrong. No connection (after [`send`] tried twice) and a stalled stream
/// (the HTTP client's read timeout) count as down.
pub fn outage(err: &anyhow::Error) -> Option<Outage> {
    for cause in err.chain() {
        if let Some(api) = cause.downcast_ref::<ApiError>() {
            return api.outage();
        }
        if let Some(http) = cause.downcast_ref::<reqwest::Error>()
            && (http.is_connect() || http.is_timeout())
        {
            return Some(Outage::Down);
        }
    }
    None
}

/// Whether `err` (or any cause in its chain) is an upstream HTTP 404 [`ApiError`].
pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<ApiError>())
        .is_some_and(|api| api.status == reqwest::StatusCode::NOT_FOUND)
}

/// Whether a failed flex-tier request is worth retrying on the standard tier.
/// Auth failures (401/403) and out-of-credit errors will fail on standard too.
pub fn retry_without_flex(err: &anyhow::Error) -> bool {
    if outage(err) == Some(Outage::OutOfCredit) {
        return false;
    }
    !err.chain().any(|cause| {
        cause
            .downcast_ref::<ApiError>()
            .is_some_and(|api| matches!(api.status.as_u16(), 401 | 403))
    })
}

/// The main provider is out: why, since when, and when to try it again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Switched {
    pub outage: Outage,
    pub since: DateTime<Utc>,
    pub retry_at: DateTime<Utc>,
}

/// Whether chat has moved to the backup, shared by everything that answers.
pub struct State {
    main: &'static str,
    backup: &'static str,
    /// Active switch and the timestamp of the most recent failure that established/extended it.
    switched: Mutex<Option<(Switched, DateTime<Utc>)>>,
}

impl State {
    pub fn new(main: &'static str, backup: &'static str) -> State {
        State {
            main,
            backup,
            switched: Mutex::new(None),
        }
    }

    pub fn switched(&self) -> Option<Switched> {
        self.switched.lock().unwrap().map(|(s, _)| s)
    }

    /// Whether a new answer should go to the backup: switched, and not yet time to retry.
    pub fn use_backup(&self, now: DateTime<Utc>) -> bool {
        self.switched().is_some_and(|s| now < s.retry_at)
    }

    /// The main provider failed. An outage moves chat to the backup (or keeps it there
    /// after a retry that failed); any other error changes nothing.
    pub fn failed(&self, err: &anyhow::Error, now: DateTime<Utc>) {
        let Some(outage) = outage(err) else {
            return;
        };
        let retry_at = now + outage.retry_after();
        let mut switched = self.switched.lock().unwrap();
        // Don't let a shorter backoff (e.g. a concurrent 1 h Down error) shorten or
        // overwrite an active 24 h OutOfCredit backoff.
        if let Some((current, _)) = *switched
            && (retry_at <= current.retry_at
                || (current.outage == Outage::OutOfCredit
                    && outage == Outage::Down
                    && now < current.retry_at))
        {
            return;
        }
        let (main, backup) = (display_name(self.main), display_name(self.backup));
        match *switched {
            None => warn!(
                "{main} {} ({err:#}); chat uses {backup} until {retry_at}",
                outage.describe()
            ),
            Some(_) => info!(
                "{main} still {}; trying again at {retry_at}",
                outage.describe()
            ),
        }
        let since = switched.map_or(now, |(s, _)| s.since);
        *switched = Some((
            Switched {
                outage,
                since,
                retry_at,
            },
            now,
        ));
    }

    /// The main provider answered, so chat is back on it — unless this request started
    /// before a newer outage switch (so an already-in-flight stream finishing cannot wipe
    /// out a newer 24 h `OutOfCredit` or `Down` backoff).
    pub fn worked(&self, started: DateTime<Utc>) {
        let mut switched = self.switched.lock().unwrap();
        if let Some((_, last_failed)) = *switched {
            if started < last_failed {
                return;
            }
            *switched = None;
            let (main, backup) = (display_name(self.main), display_name(self.backup));
            warn!("{main} works again; chat is back on it instead of {backup}");
        }
    }
}

/// The main provider, reporting how each answer went to [`State`].
pub struct Watched {
    pub inner: Arc<dyn ChatProvider>,
    pub state: Arc<State>,
}

#[async_trait]
impl ChatProvider for Watched {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn sends_full_history(&self) -> bool {
        self.inner.sends_full_history()
    }

    fn watches_video(&self) -> bool {
        self.inner.watches_video()
    }

    fn hears_audio(&self) -> bool {
        self.inner.hears_audio()
    }

    fn opens_files(&self) -> bool {
        self.inner.opens_files()
    }

    fn supports_cached_media_refs(&self) -> bool {
        self.inner.supports_cached_media_refs()
    }

    async fn cached_upload_for_url(&self, canonical_url: &str) -> Option<CachedMediaRef> {
        self.inner.cached_upload_for_url(canonical_url).await
    }

    async fn record_uploaded_url(&self, url: &str, key: [u8; 32], mime: &str, name: &str) {
        self.inner.record_uploaded_url(url, key, mime, name).await;
    }

    async fn stream(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
        let started = Utc::now();
        let mut events = match self.inner.stream(request).await {
            Ok(events) => events,
            Err(err) => {
                self.state.failed(&err, Utc::now());
                return Err(err);
            }
        };
        // Pass the events on, noting how the answer ends. When the caller stops listening,
        // the inner receiver is dropped too, which stops the request.
        let (sender, receiver) = mpsc::channel(64);
        let state = self.state.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match &event {
                    Ok(ChatEvent::Done(_)) => state.worked(started),
                    Err(err) => state.failed(err, Utc::now()),
                    Ok(_) => {}
                }
                if sender.send(event).await.is_err() {
                    break;
                }
            }
        });
        Ok(receiver)
    }

    async fn download_file(&self, file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
        self.inner.download_file(file).await
    }

    async fn maintain_uploads(&self, now: DateTime<Utc>) {
        self.inner.maintain_uploads(now).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(status: u16, message: &str) -> anyhow::Error {
        ApiError {
            provider: "claude",
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            message: message.into(),
        }
        .into()
    }

    #[test]
    fn tells_outages_from_bad_requests() {
        let credit = api_error(
            400,
            "Your credit balance is too low to access the Anthropic API.",
        );
        assert_eq!(outage(&credit), Some(Outage::OutOfCredit));
        assert_eq!(outage(&api_error(529, "Overloaded")), Some(Outage::Down));
        assert_eq!(
            outage(&api_error(500, "Internal error")),
            Some(Outage::Down)
        );
        assert_eq!(outage(&api_error(400, "messages: bad")), None);
        assert_eq!(outage(&api_error(401, "invalid x-api-key")), None);
        assert_eq!(outage(&api_error(429, "rate limited")), None);
        // Wrapped in context, it's still found.
        assert_eq!(
            outage(&api_error(503, "down").context("answering")),
            Some(Outage::Down)
        );
        assert_eq!(outage(&anyhow::anyhow!("something else")), None);
        // OpenAI out of credit.
        let quota = ApiError {
            provider: "openai",
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            message: "You exceeded your current quota, please check your plan and billing \
                      details."
                .into(),
        };
        assert_eq!(quota.outage(), Some(Outage::OutOfCredit));
        // An OpenAI rate limit that mentions the billing page isn't out of credit.
        let rate_limit = ApiError {
            provider: "openai",
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            message: "Rate limit reached for requests. Visit \
                      https://platform.openai.com/account/billing to increase it."
                .into(),
        };
        assert_eq!(rate_limit.outage(), None);
    }

    #[test]
    fn a_spending_limit_is_like_no_credit() {
        let limit = api_error(
            400,
            "You have reached your specified workspace API usage limits. You will regain \
             access on 2026-11-01 at 00:00 UTC.",
        );
        assert_eq!(outage(&limit), Some(Outage::OutOfCredit));
        // Whatever status it comes with.
        let limit = api_error(429, "You have reached your specified API usage limits.");
        assert_eq!(outage(&limit), Some(Outage::OutOfCredit));
        assert_eq!(Outage::OutOfCredit.retry_after(), TimeDelta::days(1));
    }

    #[tokio::test]
    async fn no_connection_is_tried_twice_then_down() {
        // Nothing listens on this port once the listener is dropped.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        // No proxy, so the connection really fails.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let started = std::time::Instant::now();
        let err = send(client.get(format!("http://{address}/")))
            .await
            .unwrap_err();
        assert!(started.elapsed() >= RECONNECT_WAIT);
        assert_eq!(outage(&anyhow::Error::new(err)), Some(Outage::Down));
    }

    #[test]
    fn switches_and_comes_back() {
        let state = State::new("claude", "openai");
        let now = Utc::now();
        assert!(!state.use_backup(now));

        // A bad request doesn't switch.
        state.failed(&api_error(400, "messages: bad"), now);
        assert!(!state.use_backup(now));

        // Out of credit: the backup for a day.
        state.failed(&api_error(400, "credit balance is too low"), now);
        assert!(state.use_backup(now + TimeDelta::hours(23)));
        assert!(!state.use_backup(now + TimeDelta::hours(24)));

        // The retry a day later fails because Claude is down now: another hour, and the
        // switch keeps its start.
        let later = now + TimeDelta::hours(24);
        state.failed(&api_error(529, "Overloaded"), later);
        let switched = state.switched().unwrap();
        assert_eq!(switched.outage, Outage::Down);
        assert_eq!(switched.since, now);
        assert_eq!(switched.retry_at, later + TimeDelta::hours(1));

        // A stale request that started before the latest failure doesn't clear the switch.
        state.worked(now);
        assert_eq!(state.switched(), Some(switched));

        // A request started after the failure clears it.
        state.worked(later + TimeDelta::hours(1));
        assert_eq!(state.switched(), None);
    }

    #[test]
    fn in_flight_stream_does_not_clear_newer_out_of_credit_switch() {
        let state = State::new("claude", "openai");
        let stream_started = Utc::now();
        let failed_at = stream_started + TimeDelta::seconds(5);

        state.failed(&api_error(400, "credit balance is too low"), failed_at);
        let switched = state.switched().unwrap();
        assert_eq!(switched.outage, Outage::OutOfCredit);

        // The earlier in-flight stream finishes and calls worked(stream_started).
        state.worked(stream_started);
        assert_eq!(state.switched(), Some(switched));
        assert!(state.use_backup(failed_at + TimeDelta::hours(12)));

        // A fresh retry after retry_at succeeds and clears the switch.
        state.worked(failed_at + TimeDelta::days(1));
        assert_eq!(state.switched(), None);
    }

    #[test]
    fn concurrent_down_does_not_downgrade_out_of_credit() {
        let state = State::new("claude", "openai");
        let now = Utc::now();

        // Out of credit sets a 24 h backoff.
        state.failed(&api_error(400, "credit balance is too low"), now);
        let original = state.switched().unwrap();
        assert_eq!(original.outage, Outage::OutOfCredit);
        assert_eq!(original.retry_at, now + TimeDelta::days(1));

        // A concurrent Down error shortly after must not shorten it to 1 h.
        state.failed(&api_error(529, "Overloaded"), now + TimeDelta::minutes(1));
        assert_eq!(state.switched(), Some(original));

        // Even late in the 24 h window, before retry_at, Down keeps OutOfCredit intact.
        state.failed(
            &api_error(503, "Unavailable"),
            now + TimeDelta::hours(23) + TimeDelta::minutes(30),
        );
        assert_eq!(state.switched(), Some(original));
    }

    #[test]
    fn retry_without_flex_skips_auth_and_credit_errors() {
        assert!(!retry_without_flex(&api_error(401, "invalid api key")));
        assert!(!retry_without_flex(&api_error(403, "forbidden")));
        assert!(!retry_without_flex(&api_error(
            429,
            "You exceeded your current quota"
        )));
        assert!(!retry_without_flex(&api_error(
            400,
            "Your credit balance is too low"
        )));
        // Transient capacity / unsupported flex errors still fall back to standard.
        assert!(retry_without_flex(&api_error(503, "high demand")));
        assert!(retry_without_flex(&api_error(429, "rate limited")));
        assert!(retry_without_flex(&api_error(400, "unsupported tier")));
    }

    #[test]
    fn is_not_found_detects_wrapped_404_api_error() {
        assert!(is_not_found(&api_error(404, "missing")));
        assert!(is_not_found(
            &api_error(404, "missing").context("stream failed")
        ));
        assert!(!is_not_found(&api_error(500, "server error")));
        assert!(!is_not_found(&anyhow::anyhow!("not found")));
    }

    #[tokio::test]
    async fn watched_forwards_cached_media_ref_methods() {
        type RecordedUpload = (String, [u8; 32], String, String);

        #[derive(Default)]
        struct SpyProvider {
            recorded: Mutex<Vec<RecordedUpload>>,
        }

        #[async_trait]
        impl ChatProvider for SpyProvider {
            fn name(&self) -> &'static str {
                "claude"
            }

            fn model(&self) -> &str {
                "claude-opus-5-5"
            }

            fn supports_cached_media_refs(&self) -> bool {
                true
            }

            async fn cached_upload_for_url(&self, canonical_url: &str) -> Option<CachedMediaRef> {
                Some(CachedMediaRef {
                    key: [7u8; 32],
                    mime: "image/png".into(),
                    name: format!("hit:{canonical_url}"),
                })
            }

            async fn record_uploaded_url(&self, url: &str, key: [u8; 32], mime: &str, name: &str) {
                self.recorded.lock().unwrap().push((
                    url.to_string(),
                    key,
                    mime.to_string(),
                    name.to_string(),
                ));
            }

            async fn stream(
                &self,
                _request: ChatRequest,
            ) -> anyhow::Result<mpsc::Receiver<anyhow::Result<ChatEvent>>> {
                unreachable!()
            }

            async fn download_file(&self, _file: &GeneratedFile) -> anyhow::Result<Vec<u8>> {
                unreachable!()
            }
        }

        let inner = Arc::new(SpyProvider::default());
        let watched = Watched {
            inner: inner.clone(),
            state: Arc::new(State::new("claude", "openai")),
        };

        assert!(watched.supports_cached_media_refs());
        let hit = watched
            .cached_upload_for_url("https://cdn.discordapp.com/attachments/1/2/cat.png")
            .await
            .unwrap();
        assert_eq!(hit.key, [7u8; 32]);
        assert_eq!(hit.mime, "image/png");
        assert_eq!(
            hit.name,
            "hit:https://cdn.discordapp.com/attachments/1/2/cat.png"
        );

        watched
            .record_uploaded_url(
                "https://cdn.discordapp.com/attachments/1/2/dog.png",
                [9u8; 32],
                "image/jpeg",
                "dog.jpeg",
            )
            .await;
        let recorded = inner.recorded.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &[(
                "https://cdn.discordapp.com/attachments/1/2/dog.png".to_string(),
                [9u8; 32],
                "image/jpeg".to_string(),
                "dog.jpeg".to_string(),
            )]
        );
    }
}
