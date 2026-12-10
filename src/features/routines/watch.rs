//! Zero-cost HTTP/RSS/Atom change watcher for `routines`.
//!
//! Fetches a configured `watch_url` with conditional GET (`If-None-Match` / `If-Modified-Since`),
//! normalizes RSS/Atom feeds, JSON, HTML, or plain text to strip volatile boilerplate, and hashes
//! the result with 128-bit FNV-1a. When nothing changed, the scheduler skips the LLM completely
//! ($0 AI cost, zero daily AI budget consumed).
//!
//! All requests enforce strict SSRF protection: only public `http://` and `https://` hosts,
//! `PublicOnlyDns`, per-hop redirect validation, `no_proxy()`, 15 s timeout, and a 2 MiB cap.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, bail};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, USER_AGENT};

use crate::util::media;
use crate::util::shorten;

/// Maximum bytes downloaded from a watched URL (2 MiB).
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum normalized bytes hashed for non-feed bodies.
const MAX_HASH_BYTES: usize = 256 * 1024;
/// Maximum characters stored in `watch_snippet` and sent to Vivy on a change.
pub const MAX_SNIPPET_CHARS: usize = 2500;
/// Maximum RSS/Atom items extracted for hashing and snippet building.
const MAX_FEED_ITEMS: usize = 15;
/// HTTP timeout for scheduled polls.
const POLL_TIMEOUT: Duration = Duration::from_secs(15);
/// Shorter HTTP timeout when seeding the initial baseline inside `schedule_routine`.
pub const SEED_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    Feed,
    Json,
    Html,
    Text,
}

impl ContentKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Feed => "feed",
            Self::Json => "JSON",
            Self::Html => "webpage",
            Self::Text => "text",
        }
    }
}

/// Snapshot captured when a watched URL is fetched and differs from the previous hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSnapshot {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub hash: String,
    pub snippet: String,
    pub kind: ContentKind,
    pub item_count: Option<usize>,
}

/// Result of polling a routine's `watch_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchCheck {
    /// Either HTTP `304 Not Modified` or normalized content hash matched `prev_hash`.
    Unchanged {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Content changed (or had no previous hash yet).
    Changed(WatchSnapshot),
}

/// Validates that `raw_url` is a public `http://` or `https://` URL with no embedded credentials.
pub fn validate_watch_url(raw_url: &str) -> std::result::Result<Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("`watch_url` is empty.".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid `watch_url`: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("`watch_url` must start with http:// or https://.".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("`watch_url` must not contain credentials.".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "`watch_url` is missing a host.".to_string())?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>()
        && !is_public_ip(ip)
    {
        return Err(format!(
            "`watch_url` host '{host}' is not a public address."
        ));
    }
    media::check_url(trimmed)?;
    Ok(parsed)
}

/// Extracts a short display host from a watch URL (e.g. `github.com`).
pub fn display_host(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| shorten(raw_url, 30))
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && ip.octets()[2] == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            let o = ip.octets();
            let tail = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            if s[..6] == [0; 6] && !(ip.is_unspecified() || ip.is_loopback()) {
                return is_public_ip(IpAddr::V4(tail));
            }
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public_ip(IpAddr::V4(tail));
            }
            if s[0] == 0x2002 {
                return is_public_ip(IpAddr::V4(Ipv4Addr::new(o[2], o[3], o[4], o[5])));
            }
            let first = s[0];
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

struct PublicOnlyDns;

impl Resolve for PublicOnlyDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| is_public_ip(addr.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} only resolves to private or local addresses").into());
            }
            let addrs: Addrs = Box::new(found.into_iter());
            Ok(addrs)
        })
    }
}

fn watch_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if let Err(err) = validate_watch_url(attempt.url().as_str()) {
            attempt.error(format!("redirect blocked: {err}"))
        } else {
            attempt.follow()
        }
    })
}

static WATCH_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::util::http::client_builder()
        .dns_resolver(Arc::new(PublicOnlyDns))
        .redirect(watch_redirect_policy())
        .no_proxy()
        .build()
        .expect("building routines watch HTTP client")
});

/// Polls `url` with optional conditional headers and previous content hash.
pub async fn check_url(
    url: &str,
    prev_etag: Option<&str>,
    prev_last_modified: Option<&str>,
    prev_hash: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<WatchCheck> {
    let parsed = validate_watch_url(url).map_err(anyhow::Error::msg)?;
    let mut req = WATCH_CLIENT
        .get(parsed)
        .timeout(timeout)
        .header(USER_AGENT, "VivyBot/0.2 (+https://github.com/cherryroots/vivy)")
        .header(
            ACCEPT,
            "application/atom+xml, application/rss+xml, application/xml, application/json, text/html, text/plain;q=0.8",
        );

    if let Some(etag) = prev_etag.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(IF_NONE_MATCH, etag);
    }
    if let Some(lm) = prev_last_modified.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(IF_MODIFIED_SINCE, lm);
    }

    let mut resp = req.send().await.context("fetching watched URL")?;

    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| shorten(s.trim(), 200));
    let last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| shorten(s.trim(), 120));

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(WatchCheck::Unchanged {
            etag: etag.or_else(|| prev_etag.map(str::to_string)),
            last_modified: last_modified.or_else(|| prev_last_modified.map(str::to_string)),
        });
    }

    if !resp.status().is_success() {
        bail!("watched URL returned HTTP {}", resp.status().as_u16());
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("reading watched URL body")? {
        let remaining = MAX_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        body.extend_from_slice(&chunk[..take]);
        if body.len() >= MAX_BODY_BYTES {
            break;
        }
    }

    let text = String::from_utf8_lossy(&body);
    let snap = normalize_body(&text, &content_type, etag, last_modified);
    if prev_hash.is_some_and(|prev| prev == snap.hash) {
        return Ok(WatchCheck::Unchanged {
            etag: snap.etag,
            last_modified: snap.last_modified,
        });
    }
    Ok(WatchCheck::Changed(snap))
}

/// Convenience wrapper using the standard scheduled poll timeout.
pub async fn poll_url(
    url: &str,
    prev_etag: Option<&str>,
    prev_last_modified: Option<&str>,
    prev_hash: Option<&str>,
) -> anyhow::Result<WatchCheck> {
    check_url(url, prev_etag, prev_last_modified, prev_hash, POLL_TIMEOUT).await
}

/// Normalizes an HTTP response body into a stable hash + compact snippet.
pub fn normalize_body(
    body: &str,
    content_type: &str,
    etag: Option<String>,
    last_modified: Option<String>,
) -> WatchSnapshot {
    let trimmed = body.trim_start();
    let looks_like_feed = content_type.contains("rss")
        || content_type.contains("atom")
        || ((content_type.contains("xml") || trimmed.starts_with('<'))
            && (contains_ci(trimmed, "<rss")
                || contains_ci(trimmed, "<feed")
                || contains_ci(trimmed, "<rdf:rdf")));

    if looks_like_feed {
        let items = parse_feed_items(trimmed, MAX_FEED_ITEMS);
        if !items.is_empty() {
            let mut hash_buf = String::new();
            let mut snippet = String::new();
            for item in &items {
                // Hash only stable item identity + title (ignoring volatile feed timestamps).
                hash_buf.push_str(&item.key);
                hash_buf.push('\u{1f}');
                hash_buf.push_str(&item.title);
                hash_buf.push('\n');

                snippet.push_str("- ");
                snippet.push_str(&shorten(&item.title, 140));
                if let Some(link) = &item.link {
                    snippet.push_str(" (");
                    snippet.push_str(&shorten(link, 160));
                    snippet.push(')');
                }
                if let Some(date) = &item.date {
                    snippet.push_str(" [");
                    snippet.push_str(&shorten(date, 40));
                    snippet.push(']');
                }
                snippet.push('\n');
            }
            return WatchSnapshot {
                etag,
                last_modified,
                hash: fnv1a_128_hex(hash_buf.as_bytes()),
                snippet: shorten(snippet.trim_end(), MAX_SNIPPET_CHARS),
                kind: ContentKind::Feed,
                item_count: Some(items.len()),
            };
        }
    }

    if content_type.contains("json") || trimmed.starts_with('{') || trimmed.starts_with('[') {
        let collapsed = collapse_ws(trimmed, MAX_HASH_BYTES);
        let snippet = shorten(&collapsed, MAX_SNIPPET_CHARS);
        return WatchSnapshot {
            etag,
            last_modified,
            hash: fnv1a_128_hex(collapsed.as_bytes()),
            snippet,
            kind: ContentKind::Json,
            item_count: None,
        };
    }

    if content_type.contains("html")
        || contains_ci(trimmed, "<!doctype html")
        || contains_ci(trimmed, "<html")
    {
        let visible = extract_html_text(trimmed, MAX_HASH_BYTES);
        let snippet = shorten(&visible, MAX_SNIPPET_CHARS);
        return WatchSnapshot {
            etag,
            last_modified,
            hash: fnv1a_128_hex(visible.as_bytes()),
            snippet,
            kind: ContentKind::Html,
            item_count: None,
        };
    }

    let collapsed = collapse_ws(trimmed, MAX_HASH_BYTES);
    let snippet = shorten(&collapsed, MAX_SNIPPET_CHARS);
    WatchSnapshot {
        etag,
        last_modified,
        hash: fnv1a_128_hex(collapsed.as_bytes()),
        snippet,
        kind: ContentKind::Text,
        item_count: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FeedItem {
    key: String,
    title: String,
    link: Option<String>,
    date: Option<String>,
}

/// Lightweight RSS 2.0 / Atom entry parser requiring no external XML crate.
fn parse_feed_items(xml: &str, max_items: usize) -> Vec<FeedItem> {
    let mut blocks = extract_blocks(xml, "item", max_items);
    if blocks.is_empty() {
        blocks = extract_blocks(xml, "entry", max_items);
    }
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let title = extract_tag_text(&block, "title")
            .map(|t| collapse_ws(&t, 240))
            .unwrap_or_default();
        let link = extract_tag_text(&block, "link")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| extract_atom_link(&block));
        let guid = extract_tag_text(&block, "guid")
            .or_else(|| extract_tag_text(&block, "id"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let date = extract_tag_text(&block, "pubDate")
            .or_else(|| extract_tag_text(&block, "published"))
            .or_else(|| extract_tag_text(&block, "updated"))
            .map(|s| collapse_ws(&s, 64))
            .filter(|s| !s.is_empty());

        let key = guid
            .or_else(|| link.clone())
            .unwrap_or_else(|| title.clone());
        if key.is_empty() && title.is_empty() {
            continue;
        }
        let display_title = if title.is_empty() { key.clone() } else { title };
        out.push(FeedItem {
            key,
            title: display_title,
            link,
            date,
        });
    }
    out
}

fn extract_blocks(xml: &str, tag: &str, max: usize) -> Vec<String> {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut pos = 0;

    while out.len() < max {
        let Some(rel_start) = lower[pos..].find(&open) else {
            break;
        };
        let start = pos + rel_start;
        let after_name = start + open.len();
        // Ensure exact tag boundary (`>` or whitespace), not `<itemprop>`.
        let next_byte = lower.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            pos = after_name;
            continue;
        }
        let Some(rel_gt) = lower[after_name..].find('>') else {
            break;
        };
        let body_start = after_name + rel_gt + 1;
        let Some(rel_end) = lower[body_start..].find(&close) else {
            break;
        };
        let body_end = body_start + rel_end;
        out.push(xml[body_start..body_end].to_string());
        pos = body_end + close.len();
    }
    out
}

fn extract_tag_text(block: &str, tag: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let open = format!("<{}", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(&open) {
        let start = pos + rel;
        let after = start + open.len();
        let next = lower.as_bytes().get(after).copied();
        if !matches!(next, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            pos = after;
            continue;
        }
        let gt = lower[after..].find('>')? + after;
        if block.as_bytes().get(gt.saturating_sub(1)) == Some(&b'/') {
            pos = gt + 1;
            continue;
        }
        let body_start = gt + 1;
        let body_end = lower[body_start..].find(&close)? + body_start;
        let raw = &block[body_start..body_end];
        let unwrapped = unwrap_cdata(raw.trim());
        let decoded = decode_entities(&strip_tags(unwrapped));
        return Some(decoded);
    }
    None
}

fn extract_atom_link(block: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let mut pos = 0;
    let mut fallback = None;
    while let Some(rel) = lower[pos..].find("<link") {
        let start = pos + rel;
        let after = start + 5;
        let next = lower.as_bytes().get(after).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n')) {
            pos = after;
            continue;
        }
        let gt = lower[after..].find('>')? + after;
        let tag_slice = &block[start..=gt];
        if let Some(href) = extract_attr(tag_slice, "href") {
            let is_alt = extract_attr(tag_slice, "rel")
                .map(|r| r.eq_ignore_ascii_case("alternate"))
                .unwrap_or(true);
            if is_alt {
                return Some(decode_entities(&href));
            }
            if fallback.is_none() {
                fallback = Some(decode_entities(&href));
            }
        }
        pos = gt + 1;
    }
    fallback
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let idx = lower.find(&needle)? + needle.len();
    let rest = tag[idx..].trim_start();
    let quote = rest.as_bytes().first().copied()?;
    if quote == b'"' || quote == b'\'' {
        let inner = &rest[1..];
        let end = inner.find(quote as char)?;
        Some(inner[..end].to_string())
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn unwrap_cdata(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("<![CDATA[")
        && let Some(inner) = rest.strip_suffix("]]>")
    {
        return inner;
    }
    s
}

/// Strips `<script>`, `<style>`, `<noscript>`, HTML comments, and tags, returning collapsed text.
fn extract_html_text(html: &str, max_bytes: usize) -> String {
    let without_comments = strip_delimited(html, "<!--", "-->");
    let no_script = strip_tag_block(&without_comments, "script");
    let no_style = strip_tag_block(&no_script, "style");
    let no_noscript = strip_tag_block(&no_style, "noscript");
    let plain = strip_tags(&no_noscript);
    let decoded = decode_entities(&plain);
    collapse_ws(&decoded, max_bytes)
}

fn strip_delimited(input: &str, start_pat: &str, end_pat: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(s) = rest.find(start_pat) {
        out.push_str(&rest[..s]);
        let after = &rest[s + start_pat.len()..];
        match after.find(end_pat) {
            Some(e) => rest = &after[e + end_pat.len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;

    while let Some(rel) = lower[pos..].find(&open) {
        let start = pos + rel;
        let after = start + open.len();
        let next = lower.as_bytes().get(after).copied();
        if !matches!(next, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            out.push_str(&input[pos..after]);
            pos = after;
            continue;
        }
        out.push_str(&input[pos..start]);
        match lower[after..].find(&close) {
            Some(rel_end) => pos = after + rel_end + close.len(),
            None => return out,
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn collapse_ws(input: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_bytes));
    let mut last_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !last_space {
                if out.len() + 1 > max_bytes {
                    break;
                }
                out.push(' ');
                last_space = true;
            }
        } else {
            if out.len() + ch.len_utf8() > max_bytes {
                break;
            }
            out.push(ch);
            last_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    let head_len = haystack.len().min(4096);
    let mut end = head_len;
    while !haystack.is_char_boundary(end) {
        end -= 1;
    }
    haystack[..end].to_ascii_lowercase().contains(needle_lower)
}

/// Deterministic 128-bit FNV-1a hex digest (zero external crates).
pub fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_watch_url_blocks_private_and_non_http() {
        assert!(validate_watch_url("https://github.com/rust-lang/rust/releases.atom").is_ok());
        assert!(validate_watch_url("http://example.com/feed.xml").is_ok());

        for bad in [
            "",
            "ftp://example.com/file",
            "file:///etc/passwd",
            "https://user:pass@example.com/",
            "http://127.0.0.1:8080/status",
            "http://localhost/admin",
            "http://192.168.1.1/",
            "http://10.0.0.5/",
            "http://100.82.110.124:8765/health",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
        ] {
            assert!(
                validate_watch_url(bad).is_err(),
                "expected watch URL to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn rss_normalization_ignores_volatile_build_timestamps() {
        let rss_v1 = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel>
            <title>Test Blog</title>
            <lastBuildDate>Thu, 10 Dec 2026 10:00:00 GMT</lastBuildDate>
            <item>
                <guid>post-2</guid>
                <title><![CDATA[Patch 2.1 &amp; Notes]]></title>
                <link>https://example.com/p2</link>
                <pubDate>Thu, 10 Dec 2026 09:00:00 GMT</pubDate>
            </item>
            <item>
                <guid>post-1</guid>
                <title>Patch 2.0</title>
                <link>https://example.com/p1</link>
            </item>
        </channel></rss>"#;

        let rss_v2_same_items = rss_v1.replace("10:00:00 GMT", "11:00:00 GMT");
        let s1 = normalize_body(rss_v1, "application/rss+xml", None, None);
        let s2 = normalize_body(&rss_v2_same_items, "application/rss+xml", None, None);
        assert_eq!(s1.kind, ContentKind::Feed);
        assert_eq!(s1.item_count, Some(2));
        assert_eq!(s1.hash, s2.hash);
        assert!(s1.snippet.contains("Patch 2.1 & Notes"));

        let rss_v3_new_item = rss_v1.replacen(
            "<item>",
            "<item><guid>post-3</guid><title>Hotfix 2.1.1</title><link>https://example.com/p3</link></item><item>",
            1,
        );
        let s3 = normalize_body(&rss_v3_new_item, "application/rss+xml", None, None);
        assert_ne!(s1.hash, s3.hash);
        assert_eq!(s3.item_count, Some(3));
    }

    #[test]
    fn atom_feed_extracts_href_and_ids() {
        let atom = r#"<?xml version="1.0" encoding="utf-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
            <title>Releases</title>
            <updated>2026-12-10T10:00:00Z</updated>
            <entry>
                <id>tag:github.com,2008:Repository/1/v1.2.3</id>
                <title>v1.2.3 Release</title>
                <link rel="alternate" type="text/html" href="https://github.com/org/repo/releases/tag/v1.2.3"/>
                <updated>2026-12-10T09:00:00Z</updated>
            </entry>
        </feed>"#;
        let snap = normalize_body(atom, "application/atom+xml", None, None);
        assert_eq!(snap.kind, ContentKind::Feed);
        assert_eq!(snap.item_count, Some(1));
        assert!(snap.snippet.contains("v1.2.3 Release"));
        assert!(
            snap.snippet
                .contains("https://github.com/org/repo/releases/tag/v1.2.3")
        );
    }

    #[test]
    fn html_normalization_strips_scripts_styles_and_comments() {
        let html_a = r#"<!doctype html><html><head>
            <style>.x { color: red; }</style>
            <script>window.csrf = "nonce-11111";</script>
        </head><body>
            <!-- generated at 12:00 -->
            <h1>Game Patch 4.2</h1><p>Buffed sword damage.</p>
        </body></html>"#;
        let html_b = html_a
            .replace("nonce-11111", "nonce-99999")
            .replace("12:00", "13:00");
        let a = normalize_body(html_a, "text/html", None, None);
        let b = normalize_body(&html_b, "text/html", None, None);
        assert_eq!(a.kind, ContentKind::Html);
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.snippet, "Game Patch 4.2 Buffed sword damage.");
    }
}
