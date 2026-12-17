//! Windows native desktop window (`tao`) hosting the embedded WebView2 dashboard (`wry`).

#![cfg(target_os = "windows")]

use std::borrow::Cow;
use std::path::Path;

use tao::dpi::LogicalSize;
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Icon as WindowIcon, Theme, Window, WindowBuilder, WindowId};
use tray_icon::TrayIconEvent;
use tray_icon::menu::MenuEvent;
use wry::http::{Response, StatusCode, header};
use wry::{
    ScrollBarStyle, Theme as WebViewTheme, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows,
};

use crate::log;
use crate::ui::commands::{self, UiActionResult};
use crate::ui::protocol::UiPushPayload;

const DARK_BG: (u8, u8, u8, u8) = (15, 17, 23, 255);
const MAX_IPC_MESSAGE_BYTES: usize = 1024 * 1024;

/// Custom events delivered to the `tao` event loop from WebView IPC, background threads,
/// and tray/menu callbacks.
#[derive(Debug)]
pub enum UserEvent {
    IpcMessage(String),
    IpcReply { req_id: u64, result: UiActionResult },
    PushNow,
    SyncTrayStartup(bool),
    SyncTrayPaused(bool),
    TrayIcon(TrayIconEvent),
    Menu(MenuEvent),
    ExitApp,
}

/// Hosts the dashboard `WebView` inside a dark-themed native `tao::window::Window`.
///
/// Field drop order is significant on Windows: `webview` must drop before `window` (so
/// `ICoreWebView2Controller` detaches its subclass from a live `HWND`), and both must
/// drop before `_web_context`.
pub struct DashboardWindow {
    webview: WebView,
    window: Window,
    _web_context: WebContext,
    proxy: EventLoopProxy<UserEvent>,
    ui_ready: bool,
}

impl DashboardWindow {
    /// Attempt to create the native window and WebView2 instance.
    ///
    /// Returns `None` (logging a warning) if WebView2 Runtime is missing or initialization
    /// fails so the worker falls back gracefully to tray-only mode.
    pub fn try_create(
        event_loop: &EventLoopWindowTarget<UserEvent>,
        proxy: EventLoopProxy<UserEvent>,
        data_dir: &Path,
        visible: bool,
        icon: Option<WindowIcon>,
    ) -> Option<Self> {
        let window = match WindowBuilder::new()
            .with_title("Vivy GPU Worker")
            .with_inner_size(LogicalSize::new(980.0, 680.0))
            .with_min_inner_size(LogicalSize::new(760.0, 520.0))
            .with_theme(Some(Theme::Dark))
            .with_background_color(DARK_BG)
            .with_visible(visible)
            .with_focused(visible)
            .with_window_icon(icon)
            .build(event_loop)
        {
            Ok(w) => w,
            Err(e) => {
                log::warn(&format!(
                    "Failed to create dashboard window ({e}); continuing in tray-only mode"
                ));
                return None;
            }
        };

        let mut web_context = WebContext::new(Some(data_dir.join("webview2")));
        let ipc_proxy = proxy.clone();

        let webview = match WebViewBuilder::with_web_context(&mut web_context)
            .with_theme(WebViewTheme::Dark)
            .with_scroll_bar_style(ScrollBarStyle::FluentOverlay)
            .with_background_color(DARK_BG)
            .with_visible(true)
            .with_focused(visible)
            .with_clipboard(true)
            .with_custom_protocol(
                crate::ui::DASHBOARD_PROTOCOL.into(),
                move |_webview_id, request| build_dashboard_response(request.uri().path()),
            )
            .with_url(crate::ui::DASHBOARD_URL)
            .with_navigation_handler(|url| {
                let allowed = crate::ui::is_allowed_dashboard_url(&url);
                if !allowed {
                    log::warn(&format!("Blocked unexpected dashboard navigation: {url}"));
                }
                allowed
            })
            .with_drag_drop_handler(|_| true)
            .with_new_window_req_handler(|_| false)
            .with_ipc_handler(move |req| {
                let uri = req.uri().to_string();
                if !crate::ui::is_allowed_dashboard_url(&uri) {
                    log::warn(&format!(
                        "Ignored dashboard IPC from unexpected origin: {uri}"
                    ));
                    return;
                }
                if req.body().len() <= MAX_IPC_MESSAGE_BYTES {
                    let _ = ipc_proxy.send_event(UserEvent::IpcMessage(req.body().clone()));
                }
            })
            .build(&window)
        {
            Ok(wv) => wv,
            Err(e) => {
                log::warn(&format!(
                    "WebView2 unavailable ({e}); continuing in tray-only mode"
                ));
                return None;
            }
        };

        Some(Self {
            webview,
            window,
            _web_context: web_context,
            proxy,
            ui_ready: false,
        })
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    pub fn is_visible(&self) -> bool {
        self.window.is_visible()
    }

    pub fn show_and_focus(&self) {
        self.window.set_minimized(false);
        self.window.set_visible(true);
        self.window.set_focus();
        let _ = self.webview.focus();
        let _ = self.proxy.send_event(UserEvent::PushNow);
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }

    pub fn mark_ready(&mut self) {
        self.ui_ready = true;
    }

    pub fn is_ready(&self) -> bool {
        self.ui_ready
    }

    pub fn reply(&self, req_id: u64, result: &UiActionResult) {
        let script = commands::format_reply_script(req_id, result);
        if let Err(e) = self.webview.evaluate_script(&script) {
            log::warn(&format!("Failed to evaluate IPC reply script: {e}"));
        }
    }

    pub fn push(&self, payload: &UiPushPayload) {
        let script = commands::format_push_script(payload);
        if let Err(e) = self.webview.evaluate_script(&script) {
            log::warn(&format!("Failed to evaluate UI push script: {e}"));
        }
    }
}

/// Serve the embedded offline dashboard over the custom `vivy://localhost/` protocol.
fn build_dashboard_response(path: &str) -> Response<Cow<'static, [u8]>> {
    match path {
        "" | "/" | "/index.html" => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Cow::Borrowed(crate::ui::bundled_html().as_bytes()))
            .expect("static dashboard HTML response"),
        "/favicon.ico" => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Cow::Borrowed(b"".as_slice()))
            .expect("static empty favicon response"),
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Cow::Borrowed(b"Not Found".as_slice()))
            .expect("static 404 response"),
    }
}

/// Synthesize a crisp 32×32 Vivy teal window/taskbar icon (`#2bc4b4` on `#0f1117`).
pub fn make_window_icon() -> Option<WindowIcon> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let center = (SIZE as f32 - 1.0) / 2.0;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * SIZE + x) * 4;

            if dist <= 10.5 {
                rgba[idx] = 43;
                rgba[idx + 1] = 196;
                rgba[idx + 2] = 180;
                rgba[idx + 3] = 255;
            } else if dist <= 14.5 {
                rgba[idx] = 15;
                rgba[idx + 1] = 17;
                rgba[idx + 2] = 23;
                rgba[idx + 3] = 255;
            }
        }
    }

    WindowIcon::from_rgba(rgba, SIZE as u32, SIZE as u32).ok()
}
