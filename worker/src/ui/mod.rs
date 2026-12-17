//! Cross-platform desktop dashboard UI protocol, IPC commands, and offline assets.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

pub mod commands;
pub mod protocol;
#[cfg(target_os = "windows")]
pub mod window;

use std::sync::OnceLock;

const INDEX_HTML: &str = include_str!("assets/index.html");
const STYLES_CSS: &str = include_str!("assets/styles.css");
const APP_JS: &str = include_str!("assets/app.js");

/// Return the self-contained offline dashboard HTML with CSS and JS inlined.
pub fn bundled_html() -> &'static str {
    static BUNDLE: OnceLock<String> = OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            INDEX_HTML
                .replacen("/* __VIVY_CSS__ */", STYLES_CSS, 1)
                .replacen("/* __VIVY_JS__ */", APP_JS, 1)
        })
        .as_str()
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
        assert!(!html.contains("/* __VIVY_CSS__ */"));
        assert!(!html.contains("/* __VIVY_JS__ */"));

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
}
