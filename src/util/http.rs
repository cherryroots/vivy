//! Shared HTTP client builders, SSRF-safe public-only DNS/URL checks, bounded response
//! readers, and a pooled internal client for Tailscale worker daemons.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, bail};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

pub use super::sandbox_proto::is_public_ip;

/// A `reqwest` client builder with the bot's user agent and timeouts. `main.rs` builds the
/// shared client for API calls from it, and [`safe_client_builder`] adds public-only DNS,
/// redirect validation, and `no_proxy()` on top for untrusted links.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("Vivy/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        // A response that sends nothing for this long fails instead of hanging forever.
        // Generous, since AI streams can go quiet while the model thinks (Claude sends a
        // ping now and then).
        .read_timeout(Duration::from_secs(5 * 60))
}

/// DNS resolver that resolves hostnames via the OS and keeps only globally routable
/// public IP addresses (blocking loopback, RFC1918, CGNAT/Tailscale, link-local,
/// cloud metadata, ULA, and mapped/NAT64 private addresses).
pub struct PublicOnlyDns;

impl Resolve for PublicOnlyDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            // The port is replaced by the link's own; lookup_host just needs one.
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|address| is_public_ip(address.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} only leads to local or private addresses").into());
            }
            let addrs: Addrs = Box::new(found.into_iter());
            Ok(addrs)
        })
    }
}

/// Builds an SSRF-safe `reqwest::ClientBuilder` with [`PublicOnlyDns`], the caller's
/// per-hop redirect policy, and `.no_proxy()` so system proxies cannot bypass address checks.
pub fn safe_client_builder(redirect_policy: reqwest::redirect::Policy) -> reqwest::ClientBuilder {
    client_builder()
        .dns_resolver(Arc::new(PublicOnlyDns))
        .redirect(redirect_policy)
        .no_proxy()
}

/// Shared pooled HTTP client for internal Tailscale worker calls (`vivy-agyd`, remote MuJoCo
/// GPU worker). Uses a short connect timeout for fast fallback when the worker PC is offline
/// and `.no_proxy()` so proxies never intercept Tailscale traffic. Callers must set a
/// per-request `.timeout(...)`.
static INTERNAL_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("Vivy/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .expect("building internal worker HTTP client")
});

/// Returns the pooled HTTP client for internal Tailscale worker calls.
/// Always set a per-request `.timeout(...)` on requests created with this client.
pub fn internal_client() -> &'static reqwest::Client {
    &INTERNAL_CLIENT
}

/// Returns `true` if `host` is empty or names a known loopback/local/internal/Tailscale host.
pub fn is_internal_hostname(host: &str) -> bool {
    let name = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    name.is_empty()
        || name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name.ends_with(".internal")
        || name.ends_with(".ts.net")
        || name.ends_with(".home.arpa")
}

/// Validates that `raw_url` is a public `http://` or `https://` URL with no embedded
/// credentials, internal hostnames, or non-public IP literals.
pub fn check_public_url(raw_url: &str) -> Result<Url, String> {
    let url = Url::parse(raw_url.trim()).map_err(|err| format!("not a link: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{} links aren't allowed", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not contain credentials".to_string());
    }
    let host = url.host_str().unwrap_or("");
    let refused = match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(ip) => !is_public_ip(ip),
        Err(_) => is_internal_hostname(host),
    };
    if refused {
        return Err(format!("{host} is a local or private address"));
    }
    Ok(url)
}

/// Reads an HTTP response body into memory, failing if `Content-Length` or the streamed
/// payload exceeds `max_bytes`.
pub async fn read_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(length) = resp.content_length()
        && length > max_bytes as u64
    {
        bail!("response is too large ({length} bytes, over the {max_bytes} byte limit)");
    }
    let mut data = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("reading HTTP response body")? {
        if data.len().saturating_add(chunk.len()) > max_bytes {
            bail!("response exceeded the {max_bytes} byte limit");
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Reads up to `max_bytes` from an HTTP response body, stopping cleanly once the cap is
/// reached instead of failing (used by webpage/feed watchers).
pub async fn read_bounded_prefix(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("reading HTTP response body")? {
        let remaining = max_bytes.saturating_sub(data.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        data.extend_from_slice(&chunk[..take]);
        if data.len() >= max_bytes {
            break;
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    async fn serve_response(status_line: &str, headers: &str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status_line.to_string();
        let hdrs = headers.to_string();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let head = format!("HTTP/1.1 {status}\r\n{hdrs}Connection: close\r\n\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });
        format!("http://{addr}/")
    }

    #[test]
    fn check_public_url_rejects_ssrf_and_credentials() {
        for good in [
            "https://example.com/path",
            "http://1.1.1.1/",
            "https://[2606:4700:4700::1111]/",
        ] {
            assert!(check_public_url(good).is_ok(), "expected ok: {good}");
        }
        for bad in [
            "ftp://example.com/",
            "file:///etc/passwd",
            "https://user:pass@example.com/",
            "https://user@example.com/",
            "http://127.0.0.1/",
            "http://100.64.0.1:8765/",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.88.99.1/",
            "http://[::1]/",
            "http://[64:ff9b:1::1]/",
            "http://[2001::1]/",
            "http://[fec0::1]/",
            "http://localhost/",
            "http://box.tail123.ts.net/",
            "http://metadata.google.internal/",
            "http://printer.local/",
        ] {
            assert!(check_public_url(bad).is_err(), "expected err: {bad}");
        }
    }

    #[tokio::test]
    async fn read_bounded_rejects_oversized_content_length_and_chunked() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let url = serve_response("200 OK", "Content-Length: 16\r\n", vec![b'a'; 16]).await;
        let resp = client.get(&url).send().await.unwrap();
        assert_eq!(read_bounded(resp, 16).await.unwrap(), vec![b'a'; 16]);

        let url = serve_response("200 OK", "Content-Length: 17\r\n", vec![b'a'; 17]).await;
        let resp = client.get(&url).send().await.unwrap();
        let err = read_bounded(resp, 16).await.unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");

        // Without Content-Length (streamed until EOF)
        let url = serve_response("200 OK", "", vec![b'b'; 20]).await;
        let resp = client.get(&url).send().await.unwrap();
        let err = read_bounded(resp, 16).await.unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");

        // Prefix reader truncates cleanly instead of failing.
        let url = serve_response("200 OK", "", vec![b'c'; 20]).await;
        let resp = client.get(&url).send().await.unwrap();
        assert_eq!(read_bounded_prefix(resp, 10).await.unwrap(), vec![b'c'; 10]);
    }
}
