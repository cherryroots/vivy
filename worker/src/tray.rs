//! Windows system-tray icon, menu, and `tao` + `wry` desktop event loop.

#![cfg(target_os = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::EventLoopBuilderExtWindows;
use tao::window::Theme;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

use crate::log;
use crate::server::{JobRecord, StatusKind, WorkerState};
use crate::startup;
use crate::ui::commands::{self, PlatformBridge, UiActionResult, UiCommand};
use crate::ui::protocol::UiContext;
use crate::ui::window::{DashboardWindow, UserEvent, make_window_icon};
use crate::updater::{self, StagedUpdate, UpdateState, UpdateStatus};

const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(3);
const REFRESH_INTERVAL: Duration = Duration::from_millis(250);

struct AtomicFlagReset(Arc<AtomicBool>, Arc<WorkerState>);

impl Drop for AtomicFlagReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
        self.1.bump_state_rev();
    }
}

fn spawn_restart(state: Arc<WorkerState>, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        crate::drain_and_stop(&state);
        match std::env::current_exe() {
            Ok(exe) => {
                if let Err(e) = Command::new(&exe).spawn() {
                    log::warn(&format!("Failed to relaunch worker: {e}"));
                }
            }
            Err(e) => log::warn(&format!("Failed to resolve worker exe path: {e}")),
        }
        let _ = proxy.send_event(UserEvent::ExitApp);
    });
}

fn spawn_quit(state: Arc<WorkerState>, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        crate::drain_and_stop(&state);
        let _ = proxy.send_event(UserEvent::ExitApp);
    });
}

struct WindowsBridge {
    proxy: EventLoopProxy<UserEvent>,
}

impl PlatformBridge for WindowsBridge {
    fn is_run_on_startup(&self) -> bool {
        startup::is_run_on_startup()
    }

    fn set_run_on_startup(&self, enabled: bool) -> Result<(), String> {
        startup::set_run_on_startup(enabled)
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        startup::copy_to_clipboard(text)
    }

    fn open_path(&self, path: &Path, is_dir: bool) {
        if is_dir {
            startup::open_folder(path);
        } else {
            startup::open_file(path);
        }
    }

    fn apply_staged_update(
        &self,
        state: &Arc<WorkerState>,
        updates: &Arc<UpdateState>,
        staged: StagedUpdate,
    ) -> Result<bool, String> {
        Ok(crate::apply_update_with_recovery(state, updates, staged))
    }

    fn request_restart(&self, state: Arc<WorkerState>) {
        spawn_restart(state, self.proxy.clone());
    }

    fn request_quit(&self, state: Arc<WorkerState>) {
        spawn_quit(state, self.proxy.clone());
    }

    fn notify_paused_changed(&self, paused: bool) {
        let _ = self.proxy.send_event(UserEvent::SyncTrayPaused(paused));
    }

    fn notify_startup_changed(&self, enabled: bool) {
        let _ = self.proxy.send_event(UserEvent::SyncTrayStartup(enabled));
    }

    fn notify_push_needed(&self) {
        let _ = self.proxy.send_event(UserEvent::PushNow);
    }

    fn send_async_reply(&self, req_id: u64, result: UiActionResult) {
        let _ = self
            .proxy
            .send_event(UserEvent::IpcReply { req_id, result });
    }
}

pub fn run_tray(
    state: Arc<WorkerState>,
    updates: Arc<UpdateState>,
    installing_update: Arc<AtomicBool>,
    data_dir: PathBuf,
    config_path: PathBuf,
    cli_minimized: bool,
) -> Result<(), String> {
    let mut event_loop_builder = EventLoopBuilder::<UserEvent>::with_user_event();
    event_loop_builder.with_theme(Some(Theme::Dark));
    let event_loop = event_loop_builder.build();
    let proxy = event_loop.create_proxy();

    let tray_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |ev| {
        let _ = tray_proxy.send_event(UserEvent::TrayIcon(ev));
    }));

    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |ev| {
        let _ = menu_proxy.send_event(UserEvent::Menu(ev));
    }));

    let initial_visible = !state.config.start_minimized && !cli_minimized;
    let mut dash = DashboardWindow::try_create(
        &event_loop,
        proxy.clone(),
        &data_dir,
        initial_visible,
        make_window_icon(),
    );

    let base_url = state.config.base_url();
    let endpoint_default_text = format!("Endpoint: {base_url} (click to copy)");
    let copy_env_default_text = "Copy VPS .env lines".to_string();

    let open_window_item = MenuItem::new("Open Vivy Worker", dash.is_some(), None);
    let status_item = MenuItem::new("Status: Starting up…", false, None);
    let endpoint_item = MenuItem::new(&endpoint_default_text, true, None);
    let recent_submenu = Submenu::new("Recent Jobs", true);
    let mut recent_items: Vec<MenuItem> = vec![MenuItem::new("No jobs yet", false, None)];
    let _ = recent_submenu.append(&recent_items[0]);

    let startup_item = CheckMenuItem::new(
        "Run on Windows startup",
        true,
        startup::is_run_on_startup(),
        None,
    );
    let pause_item = CheckMenuItem::new("Pause rendering (use VPS)", true, false, None);
    let copy_env_item = MenuItem::new(&copy_env_default_text, true, None);
    let update_item = MenuItem::new(
        format!("Check for updates ({})", updater::current_short_sha()),
        true,
        None,
    );
    let open_logs_item = MenuItem::new("Open Logs (worker.log)", true, None);
    let open_config_item = MenuItem::new("Open Config (config.toml)", true, None);
    let open_folder_item = MenuItem::new("Open Data Folder", true, None);
    let restart_item = MenuItem::new("Restart Worker", true, None);
    let quit_item = MenuItem::new("Quit Vivy Worker", true, None);

    let menu = Menu::new();
    menu.append_items(&[
        &open_window_item,
        &PredefinedMenuItem::separator(),
        &status_item,
        &endpoint_item,
        &recent_submenu,
        &PredefinedMenuItem::separator(),
        &startup_item,
        &pause_item,
        &copy_env_item,
        &update_item,
        &PredefinedMenuItem::separator(),
        &open_logs_item,
        &open_config_item,
        &open_folder_item,
        &PredefinedMenuItem::separator(),
        &restart_item,
        &quit_item,
    ])
    .map_err(|e| format!("build tray menu: {e}"))?;

    let icon_ready = make_circle_icon([34, 197, 94]); // green
    let icon_busy = make_circle_icon([245, 158, 11]); // amber
    let icon_paused = make_circle_icon([148, 163, 184]); // slate gray
    let icon_error = make_circle_icon([239, 68, 68]); // red

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Vivy MuJoCo Worker — Starting up…")
        .with_icon(icon_busy.clone())
        .with_menu_on_left_click(dash.is_none())
        .build()
        .map_err(|e| format!("create tray icon: {e}"))?;
    let mut tray = Some(tray);

    let open_window_id = open_window_item.id().clone();
    let endpoint_id = endpoint_item.id().clone();
    let startup_id = startup_item.id().clone();
    let pause_id = pause_item.id().clone();
    let copy_env_id = copy_env_item.id().clone();
    let update_id = update_item.id().clone();
    let open_logs_id = open_logs_item.id().clone();
    let open_config_id = open_config_item.id().clone();
    let open_folder_id = open_folder_item.id().clone();
    let restart_id = restart_item.id().clone();
    let quit_id = quit_item.id().clone();

    let checking_updates = Arc::new(AtomicBool::new(false));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let log_path = log::log_path().unwrap_or_else(|| data_dir.join("worker.log"));

    let ui_ctx = Arc::new(UiContext::new(
        Arc::clone(&state),
        Arc::clone(&updates),
        data_dir.clone(),
        config_path.clone(),
        log_path.clone(),
        Arc::clone(&checking_updates),
        Arc::clone(&installing_update),
        Arc::clone(&shutting_down),
    ));
    let bridge: Arc<dyn PlatformBridge> = Arc::new(WindowsBridge {
        proxy: proxy.clone(),
    });

    let mut copy_env_until: Option<Instant> = None;
    let mut copy_endpoint_until: Option<Instant> = None;
    let mut last_recent_jobs: Vec<JobRecord> = Vec::new();
    let mut last_status_text = String::new();
    let mut last_update_text = String::new();
    let mut last_kind = StatusKind::Busy;
    let mut last_refresh = Instant::now();
    let mut force_refresh = true;
    let mut last_pushed_rev: u64 = 0;
    let mut last_snapshot_at = Instant::now() - Duration::from_secs(2);
    let mut force_snapshot = true;

    event_loop.run(move |event, _, control_flow| match event {
        Event::NewEvents(StartCause::Init) => {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + REFRESH_INTERVAL);
        }
        Event::WindowEvent {
            window_id,
            event: WindowEvent::CloseRequested,
            ..
        } => {
            if let Some(d) = dash.as_ref()
                && d.window_id() == window_id
            {
                d.hide();
            }
            *control_flow = ControlFlow::WaitUntil(Instant::now() + REFRESH_INTERVAL);
        }
        Event::UserEvent(user_event) => match user_event {
            UserEvent::IpcMessage(raw) => match commands::parse_ipc_request(&raw) {
                Ok(req) => {
                    if matches!(req.command, UiCommand::Ready)
                        && let Some(d) = dash.as_mut()
                    {
                        d.mark_ready();
                    }
                    if let Some(result) =
                        commands::execute_command(&ui_ctx, &bridge, req.id, req.command)
                        && let Some(d) = dash.as_ref()
                    {
                        d.reply(req.id, &result);
                    }
                }
                Err(e) => {
                    log::warn(&format!("Ignored invalid UI IPC message: {e}"));
                }
            },
            UserEvent::IpcReply { req_id, result } => {
                if let Some(d) = dash.as_ref() {
                    d.reply(req_id, &result);
                }
            }
            UserEvent::PushNow => {
                force_refresh = true;
                force_snapshot = true;
            }
            UserEvent::SyncTrayStartup(enabled) => {
                startup_item.set_checked(enabled);
            }
            UserEvent::SyncTrayPaused(paused) => {
                pause_item.set_checked(paused);
            }
            UserEvent::TrayIcon(ev) => match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some(d) = dash.as_ref() {
                        d.show_and_focus();
                    }
                }
                _ => {}
            },
            UserEvent::Menu(ev) => {
                if ev.id == open_window_id {
                    if let Some(d) = dash.as_ref() {
                        d.show_and_focus();
                    }
                } else if ev.id == endpoint_id {
                    match startup::copy_to_clipboard(&base_url) {
                        Ok(()) => {
                            log::info("Copied worker endpoint URL to clipboard");
                            endpoint_item.set_text(format!("✓ Copied Endpoint ({base_url})"));
                            copy_endpoint_until = Some(Instant::now() + COPY_FEEDBACK_DURATION);
                        }
                        Err(e) => log::warn(&format!("Failed to copy endpoint URL: {e}")),
                    }
                } else if ev.id == startup_id {
                    let want = startup_item.is_checked();
                    if let Err(e) = startup::set_run_on_startup(want) {
                        log::warn(&format!("Failed to update Run on startup: {e}"));
                        startup_item.set_checked(!want);
                    } else {
                        state.bump_state_rev();
                        log::info(&format!("Run on Windows startup set to {want}"));
                        force_refresh = true;
                    }
                } else if ev.id == pause_id {
                    let paused = pause_item.is_checked();
                    state.set_paused(paused);
                    log::info(if paused {
                        "Worker paused by user (Vivy will fall back to VPS)"
                    } else {
                        "Worker resumed by user"
                    });
                    force_refresh = true;
                } else if ev.id == copy_env_id {
                    match startup::copy_to_clipboard(&state.config.vps_env_snippet()) {
                        Ok(()) => {
                            log::info("Copied VPS .env lines to clipboard");
                            copy_env_item.set_text("✓ Copied VPS .env");
                            copy_env_until = Some(Instant::now() + COPY_FEEDBACK_DURATION);
                        }
                        Err(e) => log::warn(&format!("Failed to copy VPS .env: {e}")),
                    }
                } else if ev.id == update_id {
                    match updates.get() {
                        UpdateStatus::Available(manifest) => {
                            if !shutting_down.load(Ordering::SeqCst)
                                && !checking_updates.load(Ordering::SeqCst)
                                && installing_update
                                    .compare_exchange(
                                        false,
                                        true,
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                    )
                                    .is_ok()
                            {
                                let guard = AtomicFlagReset(
                                    Arc::clone(&installing_update),
                                    Arc::clone(&state),
                                );
                                state.bump_state_rev();
                                let st = Arc::clone(&state);
                                let up = Arc::clone(&updates);
                                let upd_proxy = proxy.clone();
                                up.set(UpdateStatus::Installing(manifest.short_sha.clone()));
                                force_refresh = true;
                                thread::spawn(move || {
                                    // Download and SHA-256 verify BEFORE shutting down the HTTP server
                                    // or hot pool so any transient error leaves the worker running.
                                    match updater::download_and_verify(&manifest) {
                                        Ok(staged) => {
                                            if crate::apply_update_with_recovery(&st, &up, staged) {
                                                drop(guard);
                                                std::process::exit(0);
                                            }
                                        }
                                        Err(e) => {
                                            log::warn(&format!(
                                                "Manual update download/verify failed: {e}"
                                            ));
                                            up.set(UpdateStatus::Failed);
                                        }
                                    }
                                    drop(guard);
                                    let _ = upd_proxy.send_event(UserEvent::PushNow);
                                });
                            }
                        }
                        UpdateStatus::Installing(_) => {}
                        _ => {
                            if !installing_update.load(Ordering::SeqCst)
                                && checking_updates
                                    .compare_exchange(
                                        false,
                                        true,
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                    )
                                    .is_ok()
                            {
                                let guard = AtomicFlagReset(
                                    Arc::clone(&checking_updates),
                                    Arc::clone(&state),
                                );
                                state.bump_state_rev();
                                let up = Arc::clone(&updates);
                                let upd_proxy = proxy.clone();
                                force_refresh = true;
                                thread::spawn(move || {
                                    match updater::check_for_update() {
                                        Ok(Some(manifest)) => {
                                            log::info(&format!(
                                                "Update available: {}",
                                                manifest.short_sha
                                            ));
                                            up.set(UpdateStatus::Available(manifest));
                                        }
                                        Ok(None) => {
                                            log::info("Already running latest Vivy Worker release");
                                            up.set(UpdateStatus::UpToDate);
                                        }
                                        Err(e) => {
                                            log::warn(&format!("Update check failed: {e}"));
                                            up.set(UpdateStatus::Failed);
                                        }
                                    }
                                    drop(guard);
                                    let _ = upd_proxy.send_event(UserEvent::PushNow);
                                });
                            }
                        }
                    }
                } else if ev.id == open_logs_id {
                    startup::open_file(&log_path);
                } else if ev.id == open_config_id {
                    startup::open_file(&config_path);
                } else if ev.id == open_folder_id {
                    startup::open_folder(&data_dir);
                } else if ev.id == restart_id {
                    if !shutting_down.swap(true, Ordering::SeqCst) {
                        log::info("Restart requested from system tray; draining active renders…");
                        spawn_restart(Arc::clone(&state), proxy.clone());
                        force_refresh = true;
                    }
                } else if ev.id == quit_id && !shutting_down.swap(true, Ordering::SeqCst) {
                    log::info("Quit requested from system tray; draining active renders…");
                    spawn_quit(Arc::clone(&state), proxy.clone());
                    force_refresh = true;
                }
            }
            UserEvent::ExitApp => {
                dash = None;
                tray = None;
                *control_flow = ControlFlow::Exit;
            }
        },
        Event::MainEventsCleared => {
            if *control_flow == ControlFlow::Exit {
                return;
            }
            if force_refresh || last_refresh.elapsed() >= REFRESH_INTERVAL {
                force_refresh = false;
                last_refresh = Instant::now();

                // Reset temporary clipboard feedback labels once expired.
                if let Some(until) = copy_env_until
                    && last_refresh >= until
                {
                    copy_env_item.set_text(&copy_env_default_text);
                    copy_env_until = None;
                }
                if let Some(until) = copy_endpoint_until
                    && last_refresh >= until
                {
                    endpoint_item.set_text(&endpoint_default_text);
                    copy_endpoint_until = None;
                }

                // Refresh Recent Jobs submenu (capped at 6 via tray_recent_jobs) when changed.
                let recent = state.tray_recent_jobs();
                if recent != last_recent_jobs {
                    for item in recent_items.drain(..) {
                        let _ = recent_submenu.remove(&item);
                    }
                    if recent.is_empty() {
                        let placeholder = MenuItem::new("No jobs yet", false, None);
                        let _ = recent_submenu.append(&placeholder);
                        recent_items.push(placeholder);
                    } else {
                        for job in &recent {
                            let row = MenuItem::new(job.format_label(), false, None);
                            let _ = recent_submenu.append(&row);
                            recent_items.push(row);
                        }
                    }
                    last_recent_jobs = recent;
                }

                // Refresh update menu label.
                let update_text = match updates.get() {
                    UpdateStatus::Installing(sha) => format!("Installing update ({sha})…"),
                    _ if checking_updates.load(Ordering::Relaxed) => "Checking for updates…".into(),
                    _ if installing_update.load(Ordering::Relaxed) => "Installing update…".into(),
                    UpdateStatus::Unknown => {
                        format!("Check for updates ({})", updater::current_short_sha())
                    }
                    UpdateStatus::UpToDate => format!(
                        "Up to date ({}) — Check again",
                        updater::current_short_sha()
                    ),
                    UpdateStatus::Available(m) => format!("Install update ({})", m.short_sha),
                    UpdateStatus::Failed => "Update check failed — Retry".into(),
                };
                if update_text != last_update_text {
                    update_item.set_text(&update_text);
                    last_update_text = update_text;
                }

                // Refresh live status text and colored status dot.
                let (kind, text) = state.status_summary();
                if text != last_status_text {
                    status_item.set_text(format!("Status: {text}"));
                    if let Some(t) = tray.as_ref() {
                        let _ = t.set_tooltip(Some(format!("Vivy MuJoCo Worker — {text}")));
                    }
                    last_status_text = text;
                }
                if kind != last_kind {
                    let icon = match kind {
                        StatusKind::Ready => icon_ready.clone(),
                        StatusKind::Busy => icon_busy.clone(),
                        StatusKind::Paused => icon_paused.clone(),
                        StatusKind::Error => icon_error.clone(),
                    };
                    if let Some(t) = tray.as_ref() {
                        let _ = t.set_icon(Some(icon));
                    }
                    last_kind = kind;
                }

                // Push live snapshot + incremental logs ONLY while window is visible and ready.
                if let Some(d) = dash.as_ref()
                    && d.is_visible()
                    && d.is_ready()
                {
                    let push_force = std::mem::take(&mut force_snapshot);
                    if let Some(payload) = ui_ctx.build_tick_payload(
                        &mut last_pushed_rev,
                        &mut last_snapshot_at,
                        push_force,
                        startup::is_run_on_startup(),
                    ) {
                        d.push(&payload);
                    }
                }
            }

            *control_flow = ControlFlow::WaitUntil(last_refresh + REFRESH_INTERVAL);
        }
        Event::LoopDestroyed => {
            dash = None;
            tray = None;
        }
        _ => {}
    });
}

/// Synthesize a crisp 32×32 RGBA tray icon (dark badge with a colored status core).
fn make_circle_icon(rgb: [u8; 3]) -> Icon {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let center = (SIZE as f32 - 1.0) / 2.0;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * SIZE + x) * 4;

            if dist <= 11.0 {
                // Bright status core
                rgba[idx] = rgb[0];
                rgba[idx + 1] = rgb[1];
                rgba[idx + 2] = rgb[2];
                rgba[idx + 3] = 255;
            } else if dist <= 14.5 {
                // Dark crisp outer ring so the icon reads on both light and dark taskbars
                rgba[idx] = 24;
                rgba[idx + 1] = 24;
                rgba[idx + 2] = 32;
                rgba[idx + 3] = 255;
            }
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).expect("valid 32x32 RGBA icon")
}
