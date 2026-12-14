//! Vivy MuJoCo GPU Worker — standalone Windows system-tray app.
//!
//! Embeds Vivy's `scripts/mujoco_*.py` files, auto-bootstraps an isolated
//! Python 3.12 + MuJoCo + FFmpeg runtime under `%LOCALAPPDATA%\VivyWorker\`,
//! keeps a warm pool of persistent Python + Filament PBR sessions, and serves
//! `/health` and `/run` over your Tailscale IP so Vivy on the VPS can offload
//! 3D physics renders to your desktop GPU (falling back cleanly whenever your
//! PC is off or paused).

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod bootstrap;
mod config;
mod hot_pool;
mod log;
mod scripts;
mod server;
#[cfg(target_os = "windows")]
mod startup;
#[cfg(target_os = "windows")]
mod tray;
mod updater;

use std::sync::Arc;
use std::thread;

use hot_pool::HotPool;
use server::{ReadyRuntime, WorkerPhase, WorkerState};
use updater::UpdateState;

fn main() {
    updater::cleanup_old_binary();
    let data_dir = config::data_dir();
    if let Err(e) = log::init(&data_dir) {
        eprintln!("vivy-worker: failed to initialize logger: {e}");
    }

    log::info(&format!(
        "Vivy Worker {} ({}) starting (data dir: {})",
        env!("CARGO_PKG_VERSION"),
        updater::current_short_sha(),
        data_dir.display()
    ));

    let (cfg, config_path, created) = match config::load_or_create(&data_dir) {
        Ok(res) => res,
        Err(e) => {
            log::error(&format!("Config error: {e}"));
            return;
        }
    };
    if created {
        log::info(&format!(
            "Created default config at {} (bind: http://{}:{})",
            config_path.display(),
            cfg.host,
            cfg.port
        ));
    }

    let scripts_dir = match scripts::extract_all(&data_dir) {
        Ok(dir) => {
            log::info(&format!(
                "Extracted embedded MuJoCo scripts to {}",
                dir.display()
            ));
            dir
        }
        Err(e) => {
            log::error(&format!("Failed to extract embedded scripts: {e}"));
            return;
        }
    };

    let state = WorkerState::new(cfg.clone());
    let updates = Arc::new(UpdateState::new());

    // Periodically check GitHub Releases for a newer verified `vivy-worker.exe`.
    let upd_state = Arc::clone(&updates);
    let upd_worker = Arc::clone(&state);
    let auto_update = cfg.auto_update;
    thread::spawn(move || {
        thread::sleep(std::time::Duration::from_secs(10));
        loop {
            match updater::check_for_update() {
                Ok(Some(manifest)) => {
                    log::info(&format!(
                        "Update available from GitHub Releases: {}",
                        manifest.short_sha
                    ));
                    if auto_update {
                        #[cfg(target_os = "windows")]
                        {
                            upd_state.set(updater::UpdateStatus::Installing(
                                manifest.short_sha.clone(),
                            ));
                            // Download and SHA-256 verify BEFORE shutting down the HTTP server
                            // or hot pool so transient download/hash errors never brick the worker.
                            match updater::download_and_verify(&manifest) {
                                Ok(staged) => {
                                    upd_worker
                                        .shutdown
                                        .store(true, std::sync::atomic::Ordering::Relaxed);
                                    upd_worker.shutdown_pool();
                                    if !upd_worker
                                        .wait_server_stopped(std::time::Duration::from_secs(10))
                                    {
                                        log::warn(
                                            "HTTP server did not exit within 10s before relaunch",
                                        );
                                    }
                                    match updater::apply_and_relaunch(staged) {
                                        Ok(()) => std::process::exit(0),
                                        Err(e) => {
                                            log::warn(&format!("Auto-update apply failed: {e}"));
                                            upd_state.set(updater::UpdateStatus::Failed);
                                        }
                                    }
                                }
                                Err(e) => {
                                    log::warn(&format!("Auto-update download/verify failed: {e}"));
                                    upd_state.set(updater::UpdateStatus::Failed);
                                }
                            }
                        }
                    } else {
                        upd_state.set(updater::UpdateStatus::Available(manifest));
                    }
                }
                Ok(None) => {
                    upd_state.set(updater::UpdateStatus::UpToDate);
                }
                Err(e) => {
                    log::info(&format!("Update check skipped: {e}"));
                }
            }
            let _ = &upd_worker;
            thread::sleep(std::time::Duration::from_secs(6 * 3600));
        }
    });

    // Start the HTTP server immediately so `/health` reports live setup progress
    // (HTTP 503 while bootstrapping, HTTP 200 once ready).
    let server_state = Arc::clone(&state);
    thread::spawn(move || {
        if let Err(e) = server::run_server(server_state.clone()) {
            log::error(&format!("HTTP server error: {e}"));
            server_state.set_phase(WorkerPhase::Error(e));
        }
    });

    // Bootstrap isolated Python + MuJoCo + FFmpeg and warm up the persistent
    // hot Python worker pool in the background so the tray icon appears at once.
    let boot_state = Arc::clone(&state);
    let boot_data_dir = data_dir.clone();
    thread::spawn(move || {
        let res = bootstrap::ensure_runtime(&boot_data_dir, scripts_dir, &cfg, |step| {
            log::info(&format!("Setup: {step}"));
            boot_state.set_phase(WorkerPhase::Bootstrapping(step.to_string()));
        });
        match res {
            Ok(env) => {
                boot_state.set_phase(WorkerPhase::Bootstrapping(
                    "Warming up GPU PBR & encoder…".into(),
                ));
                match HotPool::new_warmed(env.clone(), cfg.max_concurrent) {
                    Ok(pool) => {
                        let caps = pool.capabilities();
                        log::info(&format!(
                            "Worker ready (hot pool active: renderer={}, encoder={})",
                            caps.renderer, caps.encoder
                        ));
                        boot_state.set_phase(WorkerPhase::Ready(ReadyRuntime {
                            env,
                            pool: Some(Arc::new(pool)),
                            renderer: caps.renderer,
                            encoder: caps.encoder,
                        }));
                    }
                    Err(e) => {
                        log::warn(&format!(
                            "Hot Python pool warmup failed ({e}); falling back to per-request processes"
                        ));
                        boot_state.set_phase(WorkerPhase::Ready(ReadyRuntime {
                            env,
                            pool: None,
                            renderer: "opengl".into(),
                            encoder: "auto".into(),
                        }));
                    }
                }
            }
            Err(e) => {
                log::error(&format!("Bootstrap failed: {e}"));
                boot_state.set_phase(WorkerPhase::Error(e));
            }
        }
    });

    #[cfg(target_os = "windows")]
    {
        if let Err(e) = tray::run_tray(Arc::clone(&state), updates, data_dir, config_path) {
            log::error(&format!("Tray UI error: {e}"));
        }
        state.shutdown_pool();
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = config_path;
        log::info("Running in headless CLI mode (non-Windows). Press Ctrl+C to stop.");
        loop {
            thread::sleep(std::time::Duration::from_secs(60));
        }
    }
}
