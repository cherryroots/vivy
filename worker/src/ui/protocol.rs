//! Serialized UI state snapshots, incremental log deltas, and shared dashboard context.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Config;
use crate::hot_pool::HotPoolStats;
use crate::log::{self, LogEntry};
use crate::server::{
    ActiveJobView, JobRecord, LatencySnapshot, StatusKind, WorkerPhase, WorkerState,
};
use crate::updater::{self, UpdateState, UpdateStatus};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiMetrics {
    pub active: usize,
    pub queued: usize,
    pub max_concurrent: usize,
    pub completed: u64,
    pub failed: u64,
    pub timed_out: u64,
    pub rejected: u64,
    pub latency: LatencySnapshot,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiUpdateInfo {
    pub status: String,
    pub available_sha: Option<String>,
    pub available_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiConfigState {
    pub saved: Config,
    pub restart_required: bool,
    pub config_rev: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiSnapshot {
    pub version: &'static str,
    pub commit: &'static str,
    pub status_kind: String,
    pub status_text: String,
    pub phase: String,
    pub phase_detail: Option<String>,
    pub paused: bool,
    pub draining: bool,
    pub uptime_secs: u64,
    pub gpu: Option<&'static str>,
    pub renderer: Option<String>,
    pub encoder: Option<String>,
    pub mujoco_version: Option<String>,
    pub endpoint: String,
    pub vps_env_snippet: String,
    pub data_dir: String,
    pub config_path: String,
    pub log_path: String,
    pub metrics: UiMetrics,
    pub hot_pool: Option<HotPoolStats>,
    pub recycling_pool: bool,
    pub active_jobs: Vec<ActiveJobView>,
    pub recent_jobs: Vec<JobRecord>,
    pub update: UiUpdateInfo,
    pub config: UiConfigState,
    pub run_on_startup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogDelta {
    pub entries: Vec<LogEntry>,
    pub latest_seq: u64,
    pub reset: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiPushPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<UiSnapshot>,
    pub logs: LogDelta,
}

/// Shared state for building UI snapshots, tracking log cursors, and coordinating
/// mutually exclusive update/shutdown operations across tray, UI, and auto-updater.
pub struct UiContext {
    pub state: Arc<WorkerState>,
    pub updates: Arc<UpdateState>,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
    pub saved_config: Mutex<Config>,
    pub checking_updates: Arc<AtomicBool>,
    pub installing_update: Arc<AtomicBool>,
    pub last_log_seq: AtomicU64,
    pub pending_log_reset: AtomicBool,
    pub shutting_down: Arc<AtomicBool>,
}

impl UiContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        state: Arc<WorkerState>,
        updates: Arc<UpdateState>,
        data_dir: PathBuf,
        config_path: PathBuf,
        log_path: PathBuf,
        checking_updates: Arc<AtomicBool>,
        installing_update: Arc<AtomicBool>,
        shutting_down: Arc<AtomicBool>,
    ) -> Self {
        let initial_cfg = state.config.clone();
        updates.bind_worker_state(&state);
        Self {
            state,
            updates,
            data_dir,
            config_path,
            log_path,
            saved_config: Mutex::new(initial_cfg),
            checking_updates,
            installing_update,
            last_log_seq: AtomicU64::new(0),
            pending_log_reset: AtomicBool::new(false),
            shutting_down,
        }
    }

    pub fn build_snapshot(&self, run_on_startup: bool) -> UiSnapshot {
        let (kind, status_text) = self.state.status_summary();
        let status_kind = match kind {
            StatusKind::Ready => "ready",
            StatusKind::Busy => "busy",
            StatusKind::Paused => "paused",
            StatusKind::Error => "error",
        }
        .to_string();

        let phase_guard = self.state.phase.read().ok();
        let (phase, phase_detail, renderer, encoder, mujoco_version, hot_pool) =
            match phase_guard.as_deref() {
                Some(WorkerPhase::Bootstrapping(detail)) => (
                    "bootstrapping".to_string(),
                    Some(detail.clone()),
                    None,
                    None,
                    None,
                    None,
                ),
                Some(WorkerPhase::Ready(rt)) => (
                    "ready".to_string(),
                    None,
                    Some(rt.renderer.clone()),
                    Some(rt.encoder.clone()),
                    Some(rt.env.mujoco_version.clone()),
                    rt.pool.as_ref().map(|p| p.stats()),
                ),
                Some(WorkerPhase::Error(err)) => (
                    "error".to_string(),
                    Some(err.clone()),
                    None,
                    None,
                    None,
                    None,
                ),
                None => (
                    "error".to_string(),
                    Some("Worker state lock poisoned".to_string()),
                    None,
                    None,
                    None,
                    None,
                ),
            };
        drop(phase_guard);

        let metrics = UiMetrics {
            active: self.state.metrics.active.load(Ordering::Relaxed),
            queued: self.state.metrics.queued.load(Ordering::Relaxed),
            max_concurrent: self.state.config.max_concurrent,
            completed: self.state.metrics.completed.load(Ordering::Relaxed),
            failed: self.state.metrics.failed.load(Ordering::Relaxed),
            timed_out: self.state.metrics.timed_out.load(Ordering::Relaxed),
            rejected: self.state.metrics.rejected.load(Ordering::Relaxed),
            latency: self.state.metrics.latency_snapshot(),
            last_error: self.state.metrics.last_error(),
        };

        let update = match self.updates.get() {
            UpdateStatus::Installing(sha) => UiUpdateInfo {
                status: "installing".to_string(),
                available_sha: Some(sha),
                available_version: None,
            },
            _ if self.checking_updates.load(Ordering::Relaxed) => UiUpdateInfo {
                status: "checking".to_string(),
                available_sha: None,
                available_version: None,
            },
            _ if self.installing_update.load(Ordering::Relaxed) => UiUpdateInfo {
                status: "installing".to_string(),
                available_sha: None,
                available_version: None,
            },
            UpdateStatus::Unknown => UiUpdateInfo {
                status: "unknown".to_string(),
                available_sha: None,
                available_version: None,
            },
            UpdateStatus::UpToDate => UiUpdateInfo {
                status: "up_to_date".to_string(),
                available_sha: None,
                available_version: None,
            },
            UpdateStatus::Available(m) => UiUpdateInfo {
                status: "available".to_string(),
                available_sha: Some(m.short_sha),
                available_version: m.version,
            },
            UpdateStatus::Failed => UiUpdateInfo {
                status: "failed".to_string(),
                available_sha: None,
                available_version: None,
            },
        };

        let saved = self
            .saved_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let restart_required = saved.structural_differs_from(&self.state.config);

        UiSnapshot {
            version: env!("CARGO_PKG_VERSION"),
            commit: updater::current_short_sha(),
            status_kind,
            status_text,
            phase,
            phase_detail,
            paused: self.state.paused.load(Ordering::Relaxed),
            draining: self.state.is_draining(),
            uptime_secs: self.state.metrics.uptime_secs(),
            gpu: crate::server::detect_gpu_name(),
            renderer,
            encoder,
            mujoco_version,
            endpoint: self.state.config.base_url(),
            vps_env_snippet: self.state.config.vps_env_snippet(),
            data_dir: self.data_dir.display().to_string(),
            config_path: self.config_path.display().to_string(),
            log_path: self.log_path.display().to_string(),
            metrics,
            hot_pool,
            recycling_pool: self.state.is_recycling_pool(),
            active_jobs: self.state.active_jobs(),
            recent_jobs: self.state.recent_jobs(),
            update,
            config: UiConfigState {
                saved,
                restart_required,
                config_rev: self.state.config_rev.load(Ordering::SeqCst),
            },
            run_on_startup,
        }
    }

    pub fn take_log_delta(&self) -> LogDelta {
        let reset = self.pending_log_reset.swap(false, Ordering::SeqCst);
        let after_seq = if reset {
            0
        } else {
            self.last_log_seq.load(Ordering::SeqCst)
        };
        let (entries, latest_seq) = log::entries_since(after_seq);
        self.last_log_seq.store(latest_seq, Ordering::SeqCst);
        LogDelta {
            entries,
            latest_seq,
            reset,
        }
    }

    pub fn build_initial_payload(&self, run_on_startup: bool) -> UiPushPayload {
        self.pending_log_reset.store(false, Ordering::SeqCst);
        let (entries, latest_seq) = log::entries_since(0);
        self.last_log_seq.store(latest_seq, Ordering::SeqCst);
        UiPushPayload {
            snapshot: Some(self.build_snapshot(run_on_startup)),
            logs: LogDelta {
                entries,
                latest_seq,
                reset: true,
            },
        }
    }

    /// Build a periodic 250ms tick push payload:
    /// - Returns `None` when idle (`state_rev` unchanged, `< 1s` since last snapshot, no new logs).
    /// - Returns `snapshot: None` when only new log entries arrived (`< 1s` and `state_rev` unchanged).
    /// - Returns `snapshot: Some(...)` when `state_rev` changed, `force_snapshot` is set, or `>= 1s` elapsed.
    pub fn build_tick_payload(
        &self,
        last_state_rev: &mut u64,
        last_snapshot_at: &mut Instant,
        force_snapshot: bool,
        run_on_startup: bool,
    ) -> Option<UiPushPayload> {
        let cur_rev = self.state.state_rev.load(Ordering::SeqCst);
        let need_snapshot = force_snapshot
            || cur_rev != *last_state_rev
            || last_snapshot_at.elapsed() >= Duration::from_secs(1);
        let logs = self.take_log_delta();
        let has_logs = !logs.entries.is_empty() || logs.reset;

        if !need_snapshot && !has_logs {
            return None;
        }

        let snapshot = if need_snapshot {
            *last_state_rev = cur_rev;
            *last_snapshot_at = Instant::now();
            Some(self.build_snapshot(run_on_startup))
        } else {
            None
        };

        Some(UiPushPayload { snapshot, logs })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::bootstrap::RuntimeEnv;
    use crate::server::{JobStatus, ReadyRuntime};
    use crate::updater::ReleaseManifest;

    fn test_config() -> Config {
        Config {
            host: "100.64.0.10".into(),
            port: 8765,
            token: "0123456789abcdef0123456789abcdef".into(),
            max_concurrent: 2,
            timeout_secs: 60,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        }
    }

    pub(crate) fn test_context() -> Arc<UiContext> {
        let state = WorkerState::new(test_config());
        let updates = Arc::new(UpdateState::new());
        Arc::new(UiContext::new(
            state,
            updates,
            PathBuf::from("/tmp/vivy-data"),
            PathBuf::from("/tmp/vivy-data/config.toml"),
            PathBuf::from("/tmp/vivy-data/worker.log"),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        ))
    }

    #[test]
    fn snapshot_and_push_payload_serialize_all_expected_json_fields() {
        let ctx = test_context();
        ctx.state.set_phase(WorkerPhase::Ready(ReadyRuntime {
            env: RuntimeEnv {
                python_exe: PathBuf::from("python3"),
                scripts_dir: PathBuf::from("."),
                extra_path_dir: None,
                mujoco_version: "4.1.0".into(),
            },
            pool: None,
            renderer: "filament".into(),
            encoder: "h264_nvenc".into(),
        }));
        ctx.state.metrics.completed.store(5, Ordering::Relaxed);
        ctx.state.metrics.record_latency(420);
        ctx.state.record_job(JobRecord {
            script: "mujoco_dice.py".into(),
            ok: true,
            elapsed_ms: 420,
            finished_at: "12:00:00".into(),
            request_id: "req-42".into(),
            status: JobStatus::Ok,
            output_files: 1,
            backend: "cold".into(),
            error: None,
        });
        ctx.updates.set(UpdateStatus::Available(ReleaseManifest {
            commit: "abcdef0123456789abcdef0123456789abcdef01".into(),
            short_sha: "abcdef0".into(),
            sha256: "a".repeat(64),
            url: "https://github.com/cherryroots/vivy/releases/download/worker-latest/vivy-worker.exe".into(),
            version: Some("0.3.1".into()),
        }));

        let payload = ctx.build_initial_payload(true);
        let val = serde_json::to_value(&payload).unwrap();

        assert_eq!(val["snapshot"]["status_kind"], "ready");
        assert_eq!(val["snapshot"]["phase"], "ready");
        assert_eq!(val["snapshot"]["renderer"], "filament");
        assert_eq!(val["snapshot"]["encoder"], "h264_nvenc");
        assert_eq!(val["snapshot"]["mujoco_version"], "4.1.0");
        assert_eq!(val["snapshot"]["endpoint"], "http://100.64.0.10:8765");
        assert_eq!(val["snapshot"]["metrics"]["completed"], 5);
        assert_eq!(val["snapshot"]["metrics"]["latency"]["p50"], 420);
        assert_eq!(val["snapshot"]["recent_jobs"][0]["request_id"], "req-42");
        assert_eq!(val["snapshot"]["update"]["status"], "available");
        assert_eq!(val["snapshot"]["update"]["available_sha"], "abcdef0");
        assert_eq!(val["snapshot"]["update"]["available_version"], "0.3.1");
        assert_eq!(val["snapshot"]["config"]["restart_required"], false);
        assert_eq!(val["snapshot"]["run_on_startup"], true);
        assert_eq!(val["logs"]["reset"], true);
    }

    #[test]
    fn checking_and_restart_required_reflect_live_flags_and_saved_config() {
        let ctx = test_context();

        // checking_updates overrides Unknown/UpToDate with "checking".
        ctx.checking_updates.store(true, Ordering::SeqCst);
        let snap_checking = ctx.build_snapshot(false);
        assert_eq!(snap_checking.update.status, "checking");
        ctx.checking_updates.store(false, Ordering::SeqCst);

        // Live-only change in saved_config does NOT mark restart_required.
        {
            let mut saved = ctx.saved_config.lock().unwrap();
            saved.auto_update = true;
            saved.start_minimized = true;
        }
        assert!(!ctx.build_snapshot(false).config.restart_required);

        // Structural change in saved_config DOES mark restart_required.
        {
            let mut saved = ctx.saved_config.lock().unwrap();
            saved.port = 9001;
        }
        assert!(ctx.build_snapshot(false).config.restart_required);
    }

    #[test]
    fn take_log_delta_tracks_cursor_and_pending_reset() {
        let ctx = test_context();
        let initial = ctx.build_initial_payload(false);
        assert!(initial.logs.reset);

        ctx.pending_log_reset.store(true, Ordering::SeqCst);
        let delta = ctx.take_log_delta();
        assert!(delta.reset);
        assert!(!ctx.pending_log_reset.load(Ordering::SeqCst));

        let next = ctx.take_log_delta();
        assert!(!next.reset);
    }

    #[test]
    fn tick_payload_skips_snapshot_when_state_rev_unchanged_and_pushes_on_transitions() {
        let ctx = test_context();
        let mut last_rev = ctx.state.state_rev.load(Ordering::SeqCst);
        let mut last_snap_at = Instant::now();
        let _ = ctx.take_log_delta(); // clear any prior log cursor

        // 1. Idle tick (< 1s, unchanged state_rev, no new logs) -> None.
        assert!(
            ctx.build_tick_payload(&mut last_rev, &mut last_snap_at, false, false)
                .is_none()
        );

        // 2. New log line with unchanged state_rev (< 1s) -> logs only (`snapshot: None`).
        log::info("tick_payload_test log entry");
        let log_only = ctx
            .build_tick_payload(&mut last_rev, &mut last_snap_at, false, false)
            .expect("expected log-only payload");
        assert!(log_only.snapshot.is_none());
        assert!(!log_only.logs.entries.is_empty());
        let json_val = serde_json::to_value(&log_only).unwrap();
        assert!(json_val.get("snapshot").is_none());

        // 3. Idle again right after consuming logs -> None.
        assert!(
            ctx.build_tick_payload(&mut last_rev, &mut last_snap_at, false, false)
                .is_none()
        );

        // 4. State transition (pause / updater / config) bumps state_rev -> snapshot: Some(...).
        ctx.state.set_paused(true);
        let after_pause = ctx
            .build_tick_payload(&mut last_rev, &mut last_snap_at, false, false)
            .expect("expected snapshot on pause transition");
        assert!(after_pause.snapshot.as_ref().unwrap().paused);

        ctx.updates.set(UpdateStatus::UpToDate);
        let after_upd = ctx
            .build_tick_payload(&mut last_rev, &mut last_snap_at, false, false)
            .expect("expected snapshot on update status transition");
        assert_eq!(
            after_upd.snapshot.as_ref().unwrap().update.status,
            "up_to_date"
        );

        // 5. After 1s uptime interval elapses, snapshot refreshes even when state_rev unchanged.
        last_snap_at = Instant::now() - Duration::from_secs(2);
        let after_1s = ctx
            .build_tick_payload(&mut last_rev, &mut last_snap_at, false, false)
            .expect("expected 1s uptime refresh snapshot");
        assert!(after_1s.snapshot.is_some());
    }
}
