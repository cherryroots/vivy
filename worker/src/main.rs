//! Vivy MuJoCo GPU Worker — standalone Windows system-tray app.
//!
//! Embeds Vivy's `scripts/mujoco_*.py` files, auto-bootstraps an isolated
//! Python 3.12 + MuJoCo + FFmpeg runtime under `%LOCALAPPDATA%\VivyWorker\`,
//! and serves `/health` and `/run` over your Tailscale IP so Vivy on the VPS
//! can offload 3D physics renders to your desktop GPU (and fall back cleanly
//! whenever your PC is off or paused).

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod bootstrap;
mod config;
mod log;
mod scripts;
mod server;
#[cfg(target_os = "windows")]
mod startup;
#[cfg(target_os = "windows")]
mod tray;

use std::sync::Arc;
use std::thread;

use server::{WorkerPhase, WorkerState};

fn main() {
    let data_dir = config::data_dir();
    if let Err(e) = log::init(&data_dir) {
        eprintln!("vivy-worker: failed to initialize logger: {e}");
    }

    log::info(&format!(
        "Vivy Worker {} starting (data dir: {})",
        env!("CARGO_PKG_VERSION"),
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
                "Extracted {} embedded MuJoCo scripts to {}",
                scripts::ALLOWED_SCRIPTS.len(),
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

    // Start the HTTP server immediately so `/health` reports live setup progress
    // (HTTP 503 while bootstrapping, HTTP 200 once ready).
    let server_state = Arc::clone(&state);
    thread::spawn(move || {
        if let Err(e) = server::run_server(server_state.clone()) {
            log::error(&format!("HTTP server error: {e}"));
            server_state.set_phase(WorkerPhase::Error(e));
        }
    });

    // Bootstrap isolated Python + MuJoCo + FFmpeg in the background so the
    // tray icon appears immediately on launch.
    let boot_state = Arc::clone(&state);
    let boot_data_dir = data_dir.clone();
    thread::spawn(move || {
        let res = bootstrap::ensure_runtime(&boot_data_dir, scripts_dir, &cfg, |step| {
            log::info(&format!("Setup: {step}"));
            boot_state.set_phase(WorkerPhase::Bootstrapping(step.to_string()));
        });
        match res {
            Ok(env) => {
                log::info("Worker ready to accept GPU render requests");
                boot_state.set_phase(WorkerPhase::Ready(env));
            }
            Err(e) => {
                log::error(&format!("Bootstrap failed: {e}"));
                boot_state.set_phase(WorkerPhase::Error(e));
            }
        }
    });

    #[cfg(target_os = "windows")]
    {
        if let Err(e) = tray::run_tray(state, data_dir, config_path) {
            log::error(&format!("Tray UI error: {e}"));
        }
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
