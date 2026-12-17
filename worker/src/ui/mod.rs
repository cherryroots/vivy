//! Cross-platform desktop dashboard UI protocol, IPC commands, and offline assets.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

pub mod commands;
pub mod protocol;
#[cfg(target_os = "windows")]
pub mod window;

use std::sync::OnceLock;

/// Custom URI scheme used to serve the embedded offline dashboard in WebView2.
pub const DASHBOARD_PROTOCOL: &str = "vivy";
/// Initial URL loaded by the dashboard WebView (`wry` rewrites this to `http://vivy.localhost/` on Windows).
pub const DASHBOARD_URL: &str = "vivy://localhost/";

const INDEX_HTML: &str = include_str!("assets/index.html");
const STYLES_CSS: &str = include_str!("assets/styles.css");
const APP_JS: &str = include_str!("assets/app.js");

/// Return the self-contained offline dashboard HTML with CSS and JS inlined.
pub fn bundled_html() -> &'static str {
    static BUNDLE: OnceLock<String> = OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            INDEX_HTML
                .replacen("__VIVY_VERSION__", env!("CARGO_PKG_VERSION"), 1)
                .replacen("/* __VIVY_CSS__ */", STYLES_CSS, 1)
                .replacen("/* __VIVY_JS__ */", APP_JS, 1)
        })
        .as_str()
}

/// Return `true` only when `url` belongs to the embedded `vivy` dashboard origin.
///
/// On Windows WebView2, `wry` maps `vivy://localhost/...` to `http://vivy.localhost/...`
/// (or `https://vivy.localhost/...` when HTTPS scheme mode is enabled).
pub fn is_allowed_dashboard_url(url: &str) -> bool {
    const ALLOWED_ORIGINS: [&str; 3] = [
        "http://vivy.localhost",
        "https://vivy.localhost",
        "vivy://localhost",
    ];
    ALLOWED_ORIGINS.iter().any(|origin| {
        url.strip_prefix(origin)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_html_is_offline_under_limit_and_contains_all_tabs() {
        assert!(!STYLES_CSS.to_ascii_lowercase().contains("</style>"));
        assert!(!APP_JS.to_ascii_lowercase().contains("</script>"));

        let html = bundled_html();
        assert!(!html.is_empty());
        assert!(
            html.len() < 2 * 1024 * 1024,
            "bundled HTML ({} bytes) must stay under wry's 2 MiB Windows limit",
            html.len()
        );
        assert!(!html.contains("__VIVY_VERSION__"));
        assert!(!html.contains("/* __VIVY_CSS__ */"));
        assert!(!html.contains("/* __VIVY_JS__ */"));
        assert!(html.contains(concat!("v", env!("CARGO_PKG_VERSION"))));

        // Verify injected CSS and JS are present.
        assert!(html.contains("--accent: #2bc4b4;"));
        assert!(html.contains("window.__vivyReply"));
        assert!(html.contains("window.__vivyPush"));

        // Verify all 4 dashboard tabs and panels are present.
        for id in [
            "tab-overview",
            "tab-jobs",
            "tab-logs",
            "tab-config",
            "panel-overview",
            "panel-jobs",
            "panel-logs",
            "panel-config",
        ] {
            assert!(html.contains(id), "missing tab/panel id '{id}'");
        }

        // Zero external network/CDN links.
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
    }

    #[test]
    fn dashboard_origin_guard_allows_only_embedded_origin() {
        for allowed in [
            "http://vivy.localhost",
            "http://vivy.localhost/",
            "http://vivy.localhost/index.html",
            "http://vivy.localhost/?tab=logs#top",
            "https://vivy.localhost/",
            "vivy://localhost/",
        ] {
            assert!(
                is_allowed_dashboard_url(allowed),
                "expected allow: {allowed}"
            );
        }

        for blocked in [
            "",
            "about:blank",
            "data:text/html,<h1>hi</h1>",
            "http://vivy.localhost.evil.com/",
            "http://vivy.localhost:8080/",
            "http://vivy.localhost@evil.com/",
            "https://example.com/",
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
        ] {
            assert!(
                !is_allowed_dashboard_url(blocked),
                "expected block: {blocked}"
            );
        }
    }
}
