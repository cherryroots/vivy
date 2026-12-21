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
mod ui;
mod updater;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use bootstrap::RuntimeEnv;
use hot_pool::HotPool;
use server::{ReadyRuntime, WorkerPhase, WorkerState};
use updater::UpdateState;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
const SERVER_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const WARMUP_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];

pub(crate) fn spawn_server_thread(state: Arc<WorkerState>) {
    thread::spawn(move || {
        if let Err(e) = server::run_server(Arc::clone(&state)) {
            log::error(&format!("HTTP server error: {e}"));
            state.set_phase(WorkerPhase::Error(e));
        }
    });
}

fn install_warmed_pool(
    state: &WorkerState,
    env: RuntimeEnv,
    pool: HotPool,
    pool_gen: u64,
    log_label: &str,
) {
    let Ok(mut guard) = state.phase.write() else {
        pool.shutdown();
        return;
    };
    if state.shutdown.load(Ordering::SeqCst)
        || state.is_draining()
        || state.pool_gen.load(Ordering::SeqCst) != pool_gen
    {
        drop(guard);
        pool.shutdown();
        return;
    }
    let caps = pool.capabilities();
    log::info(&format!(
        "{log_label}renderer={}, encoder={})",
        caps.renderer, caps.encoder
    ));
    *guard = WorkerPhase::Ready(ReadyRuntime {
        env,
        pool: Some(Arc::new(pool)),
        renderer: caps.renderer,
        encoder: caps.encoder,
    });
    drop(guard);
    state.bump_state_rev();
}

pub(crate) fn warm_hot_pool(state: Arc<WorkerState>, env: RuntimeEnv) {
    let pool_gen = state.pool_gen.fetch_add(1, Ordering::SeqCst) + 1;
    match HotPool::new_warmed(env.clone(), state.config.max_concurrent) {
        Ok(pool) => {
            install_warmed_pool(
                &state,
                env,
                pool,
                pool_gen,
                "Worker ready (hot pool active: ",
            );
        }
        Err(e) => {
            log::warn(&format!(
                "Hot Python pool warmup failed ({e}); falling back to per-request processes"
            ));
            if let Ok(mut guard) = state.phase.write()
                && !state.shutdown.load(Ordering::SeqCst)
                && !state.is_draining()
                && state.pool_gen.load(Ordering::SeqCst) == pool_gen
            {
                *guard = WorkerPhase::Ready(ReadyRuntime {
                    env: env.clone(),
                    pool: None,
                    renderer: "opengl".into(),
                    encoder: "auto".into(),
                });
                drop(guard);
                state.bump_state_rev();
            }

            if !state.shutdown.load(Ordering::SeqCst)
                && !state.is_draining()
                && state.pool_gen.load(Ordering::SeqCst) == pool_gen
            {
                let retry_state = Arc::clone(&state);
                let stop_state = Arc::clone(&state);
                let max_slots = state.config.max_concurrent;
                HotPool::spawn_warmup_retry(
                    env.clone(),
                    max_slots,
                    move || {
                        stop_state.shutdown.load(Ordering::SeqCst)
                            || stop_state.is_draining()
                            || stop_state.pool_gen.load(Ordering::SeqCst) != pool_gen
                    },
                    &WARMUP_RETRY_DELAYS,
                    move |pool| {
                        install_warmed_pool(
                            &retry_state,
                            env,
                            pool,
                            pool_gen,
                            "Hot Python pool warmup retry succeeded (",
                        );
                    },
                );
            }
        }
    }
}

/// Gracefully drain active renders (up to 20s), then shut down the HTTP server and hot pool.
pub(crate) fn drain_and_stop(state: &WorkerState) {
    if !state.begin_drain(DRAIN_TIMEOUT) {
        log::warn("Active renders did not finish within 20s drain window");
    }
    state.request_shutdown();
    state.shutdown_pool();
    if !state.wait_server_stopped(SERVER_STOP_TIMEOUT) {
        log::warn("HTTP server did not exit within 10s");
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn apply_update_with_recovery(
    state: &Arc<WorkerState>,
    updates: &Arc<UpdateState>,
    staged: updater::StagedUpdate,
) -> bool {
    drain_and_stop(state);
    match updater::apply_and_relaunch(staged) {
        Ok(()) => true,
        Err(e) => {
            log::warn(&format!(
                "Update apply/relaunch failed: {e}; restoring live worker"
            ));
            updates.set(updater::UpdateStatus::Failed);
            recover_after_failed_update(state);
            false
        }
    }
}

#[cfg(target_os = "windows")]
fn recover_after_failed_update(state: &Arc<WorkerState>) {
    state.shutdown.store(false, Ordering::SeqCst);
    state.bump_state_rev();
    state.clear_drain();
    state.reset_server_stopped();
    spawn_server_thread(Arc::clone(state));

    let maybe_env = {
        state.phase.read().ok().and_then(|guard| match &*guard {
            WorkerPhase::Ready(rt) => {
                Some((rt.env.clone(), rt.renderer.clone(), rt.encoder.clone()))
            }
            _ => None,
        })
    };
    if let Some((env, renderer, encoder)) = maybe_env {
        // Replace any shut-down HotPool immediately with cold fallback, then re-warm in background.
        state.set_phase(WorkerPhase::Ready(ReadyRuntime {
            env: env.clone(),
            pool: None,
            renderer,
            encoder,
        }));
        let st = Arc::clone(state);
        thread::spawn(move || warm_hot_pool(st, env));
    }
}

#[cfg(all(not(target_os = "windows"), unix))]
mod headless_signal {
    use std::sync::atomic::{AtomicBool, Ordering};

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_sig: i32) {
        STOP_REQUESTED.store(true, Ordering::Relaxed);
    }

    pub fn install() {
        const SIGINT: i32 = 2;
        const SIGTERM: i32 = 15;
        unsafe extern "C" {
            fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
        }
        // SAFETY: `on_signal` only stores to an `AtomicBool`, which is async-signal-safe.
        unsafe {
            let _ = signal(SIGINT, on_signal);
            let _ = signal(SIGTERM, on_signal);
        }
    }

    pub fn is_stop_requested() -> bool {
        STOP_REQUESTED.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
pub(crate) fn test_python_exe() -> std::path::PathBuf {
    static PYTHON_EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    PYTHON_EXE
        .get_or_init(|| {
            for cand in ["python3", "python"] {
                if let Ok(out) = std::process::Command::new(cand)
                    .args(["-c", "import sys"])
                    .output()
                    && out.status.success()
                {
                    return std::path::PathBuf::from(cand);
                }
            }
            std::path::PathBuf::from("python3")
        })
        .clone()
}

fn main() {
    updater::cleanup_old_binary();
    let cli_minimized = config::parse_minimized_arg(std::env::args().skip(1));
    #[cfg(not(target_os = "windows"))]
    let _ = cli_minimized;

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
    updates.bind_worker_state(&state);
    let installing_update = Arc::new(AtomicBool::new(false));

    // Pre-warm GPU adapter detection off the UI thread before tray/dashboard queries `/health`.
    thread::spawn(|| {
        let _ = server::detect_gpu_name();
    });

    // Periodically check GitHub Releases for a newer verified `vivy-worker.exe`.
    let upd_state = Arc::clone(&updates);
    let upd_worker = Arc::clone(&state);
    let bg_installing = Arc::clone(&installing_update);
    thread::spawn(move || {
        #[cfg(target_os = "windows")]
        struct FlagReset(Arc<AtomicBool>, Arc<WorkerState>);
        #[cfg(target_os = "windows")]
        impl Drop for FlagReset {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
                self.1.bump_state_rev();
            }
        }

        thread::sleep(Duration::from_secs(10));
        loop {
            if upd_worker.shutdown.load(Ordering::Relaxed) || upd_worker.is_draining() {
                break;
            }
            match updater::check_for_update() {
                Ok(Some(manifest)) => {
                    log::info(&format!(
                        "Update available from GitHub Releases: {}",
                        manifest.short_sha
                    ));
                    if upd_worker.is_auto_update() {
                        #[cfg(target_os = "windows")]
                        {
                            if !upd_worker.shutdown.load(Ordering::SeqCst)
                                && !upd_worker.is_draining()
                                && bg_installing
                                    .compare_exchange(
                                        false,
                                        true,
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                    )
                                    .is_ok()
                            {
                                let _guard =
                                    FlagReset(Arc::clone(&bg_installing), Arc::clone(&upd_worker));
                                upd_worker.bump_state_rev();
                                upd_state.set(updater::UpdateStatus::Installing(
                                    manifest.short_sha.clone(),
                                ));
                                // Download and SHA-256 verify BEFORE draining or shutting down the HTTP server.
                                match updater::download_and_verify(&manifest) {
                                    Ok(staged) => {
                                        if apply_update_with_recovery(
                                            &upd_worker,
                                            &upd_state,
                                            staged,
                                        ) {
                                            std::process::exit(0);
                                        }
                                    }
                                    Err(e) => {
                                        log::warn(&format!(
                                            "Auto-update download/verify failed: {e}"
                                        ));
                                        upd_state.set(updater::UpdateStatus::Failed);
                                    }
                                }
                            }
                        }
                    } else if !bg_installing.load(Ordering::SeqCst) {
                        upd_state.set(updater::UpdateStatus::Available(manifest));
                    }
                }
                Ok(None) => {
                    if !bg_installing.load(Ordering::SeqCst) {
                        upd_state.set(updater::UpdateStatus::UpToDate);
                    }
                }
                Err(e) => {
                    log::info(&format!("Update check skipped: {e}"));
                }
            }
            thread::sleep(Duration::from_secs(6 * 3600));
        }
    });

    // Start the HTTP server immediately so `/health` reports live setup progress
    // (HTTP 503 while bootstrapping, HTTP 200 once ready).
    spawn_server_thread(Arc::clone(&state));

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
                if boot_state.shutdown.load(Ordering::SeqCst) || boot_state.is_draining() {
                    return;
                }
                boot_state.set_phase(WorkerPhase::Bootstrapping(
                    "Warming up GPU PBR & encoder…".into(),
                ));
                warm_hot_pool(boot_state, env);
            }
            Err(e) => {
                log::error(&format!("Bootstrap failed: {e}"));
                boot_state.set_phase(WorkerPhase::Error(e));
            }
        }
    });

    #[cfg(target_os = "windows")]
    {
        if let Err(e) = tray::run_tray(
            Arc::clone(&state),
            updates,
            installing_update,
            data_dir,
            config_path,
            cli_minimized,
        ) {
            log::error(&format!("Tray UI error: {e}"));
        }
        drain_and_stop(&state);
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (&config_path, &installing_update);
        #[cfg(unix)]
        headless_signal::install();
        log::info("Running in headless CLI mode (non-Windows). Press Ctrl+C to stop.");
        loop {
            #[cfg(unix)]
            if headless_signal::is_stop_requested() {
                log::info("Shutdown signal received; draining active renders…");
                drain_and_stop(&state);
                log::info("Vivy Worker exited cleanly");
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}
