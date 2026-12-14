//! Windows system-tray icon and menu (`tray-icon` + `tao`).

#![cfg(target_os = "windows")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tao::event_loop::{ControlFlow, EventLoop};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIconBuilder};

use crate::log;
use crate::server::{JobRecord, StatusKind, WorkerState};
use crate::startup;
use crate::updater::{self, UpdateState, UpdateStatus};

const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(3);

pub fn run_tray(
    state: Arc<WorkerState>,
    updates: Arc<UpdateState>,
    data_dir: PathBuf,
    config_path: PathBuf,
) -> Result<(), String> {
    let event_loop = EventLoop::new();

    let base_url = state.config.base_url();
    let endpoint_default_text = format!("Endpoint: {base_url} (click to copy)");
    let copy_env_default_text = "Copy VPS .env lines".to_string();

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
        .build()
        .map_err(|e| format!("create tray icon: {e}"))?;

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
    let mut copy_env_until: Option<Instant> = None;
    let mut copy_endpoint_until: Option<Instant> = None;
    let mut last_recent_jobs: Vec<JobRecord> = Vec::new();
    let mut last_status_text = String::new();
    let mut last_update_text = String::new();
    let mut last_kind = StatusKind::Busy;

    event_loop.run(move |_event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(250));

        // Handle tray menu clicks.
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == endpoint_id {
                startup::copy_to_clipboard(&base_url);
                log::info("Copied worker endpoint URL to clipboard");
                endpoint_item.set_text(format!("✓ Copied Endpoint ({base_url})"));
                copy_endpoint_until = Some(Instant::now() + COPY_FEEDBACK_DURATION);
            } else if ev.id == startup_id {
                let want = startup_item.is_checked();
                if let Err(e) = startup::set_run_on_startup(want) {
                    log::warn(&format!("Failed to update Run on startup: {e}"));
                    startup_item.set_checked(!want);
                } else {
                    log::info(&format!("Run on Windows startup set to {want}"));
                }
            } else if ev.id == pause_id {
                let paused = pause_item.is_checked();
                state.paused.store(paused, Ordering::Relaxed);
                log::info(if paused {
                    "Worker paused by user (Vivy will fall back to VPS)"
                } else {
                    "Worker resumed by user"
                });
            } else if ev.id == copy_env_id {
                startup::copy_to_clipboard(&state.config.vps_env_snippet());
                log::info("Copied VPS .env lines to clipboard");
                copy_env_item.set_text("✓ Copied VPS .env");
                copy_env_until = Some(Instant::now() + COPY_FEEDBACK_DURATION);
            } else if ev.id == update_id {
                let current = updates.get();
                match current {
                    UpdateStatus::Available(manifest) => {
                        let st = Arc::clone(&state);
                        let up = Arc::clone(&updates);
                        up.set(UpdateStatus::Installing(manifest.short_sha.clone()));
                        thread::spawn(move || {
                            // Download and SHA-256 verify BEFORE shutting down the HTTP server
                            // or hot pool so any transient error leaves the worker running.
                            match updater::download_and_verify(&manifest) {
                                Ok(staged) => {
                                    st.shutdown.store(true, Ordering::Relaxed);
                                    st.shutdown_pool();
                                    if !st.wait_server_stopped(Duration::from_secs(10)) {
                                        log::warn(
                                            "HTTP server did not exit within 10s before relaunch",
                                        );
                                    }
                                    match updater::apply_and_relaunch(staged) {
                                        Ok(()) => std::process::exit(0),
                                        Err(e) => {
                                            log::warn(&format!("Manual update apply failed: {e}"));
                                            up.set(UpdateStatus::Failed);
                                        }
                                    }
                                }
                                Err(e) => {
                                    log::warn(&format!(
                                        "Manual update download/verify failed: {e}"
                                    ));
                                    up.set(UpdateStatus::Failed);
                                }
                            }
                        });
                    }
                    UpdateStatus::Installing(_) => {}
                    _ => {
                        if !checking_updates.swap(true, Ordering::Relaxed) {
                            let up = Arc::clone(&updates);
                            let flag = Arc::clone(&checking_updates);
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
                                flag.store(false, Ordering::Relaxed);
                            });
                        }
                    }
                }
            } else if ev.id == open_logs_id {
                if let Some(p) = log::log_path() {
                    startup::open_file(&p);
                }
            } else if ev.id == open_config_id {
                startup::open_file(&config_path);
            } else if ev.id == open_folder_id {
                startup::open_folder(&data_dir);
            } else if ev.id == restart_id {
                log::info("Restart requested from system tray");
                state.shutdown.store(true, Ordering::Relaxed);
                state.shutdown_pool();
                if !state.wait_server_stopped(Duration::from_secs(5)) {
                    log::warn("HTTP server did not stop within 5s before restart");
                }
                match std::env::current_exe() {
                    Ok(exe) => {
                        if let Err(e) = Command::new(&exe).spawn() {
                            log::warn(&format!("Failed to relaunch worker: {e}"));
                        }
                    }
                    Err(e) => log::warn(&format!("Failed to resolve worker exe path: {e}")),
                }
                *control_flow = ControlFlow::Exit;
                return;
            } else if ev.id == quit_id {
                log::info("Quit requested from system tray");
                state.shutdown.store(true, Ordering::Relaxed);
                state.shutdown_pool();
                *control_flow = ControlFlow::Exit;
                return;
            }
        }

        // Reset temporary clipboard feedback labels once expired.
        let now = Instant::now();
        if let Some(until) = copy_env_until
            && now >= until
        {
            copy_env_item.set_text(&copy_env_default_text);
            copy_env_until = None;
        }
        if let Some(until) = copy_endpoint_until
            && now >= until
        {
            endpoint_item.set_text(&endpoint_default_text);
            copy_endpoint_until = None;
        }

        // Refresh Recent Jobs submenu when the job list changes.
        let recent = state.recent_jobs();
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
        let update_text = if checking_updates.load(Ordering::Relaxed) {
            "Checking for updates…".into()
        } else {
            match updates.get() {
                UpdateStatus::Unknown => {
                    format!("Check for updates ({})", updater::current_short_sha())
                }
                UpdateStatus::UpToDate => format!(
                    "Up to date ({}) — Check again",
                    updater::current_short_sha()
                ),
                UpdateStatus::Available(m) => format!("Install update ({})", m.short_sha),
                UpdateStatus::Installing(sha) => format!("Installing update ({sha})…"),
                UpdateStatus::Failed => "Update check failed — Retry".into(),
            }
        };
        if update_text != last_update_text {
            update_item.set_text(&update_text);
            last_update_text = update_text;
        }

        // Refresh live status text and colored status dot.
        let (kind, text) = state.status_summary();
        if text != last_status_text {
            status_item.set_text(format!("Status: {text}"));
            let _ = tray.set_tooltip(Some(format!("Vivy MuJoCo Worker — {text}")));
            last_status_text = text;
        }
        if kind != last_kind {
            let icon = match kind {
                StatusKind::Ready => icon_ready.clone(),
                StatusKind::Busy => icon_busy.clone(),
                StatusKind::Paused => icon_paused.clone(),
                StatusKind::Error => icon_error.clone(),
            };
            let _ = tray.set_icon(Some(icon));
            last_kind = kind;
        }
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
