//! Shared worker runtime state, bounded render queue, graceful drain, and rolling metrics.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::bootstrap::RuntimeEnv;
use crate::config::Config;
use crate::hot_pool::HotPool;

const MAX_HANDLER_THREADS: usize = 32;
const MAX_RECENT_JOBS: usize = 6;
const LATENCY_WINDOW: usize = 128;
const MAX_QUEUE_WAITERS: usize = 2;
const QUEUE_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_LAST_ERROR_CHARS: usize = 240;

/// Summary of one completed or failed render job for the tray's Recent Jobs submenu and `/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobRecord {
    pub script: String,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub finished_at: String,
}

impl JobRecord {
    /// Short human-readable label for a system-tray menu row.
    #[allow(dead_code)]
    pub fn format_label(&self) -> String {
        let icon = if self.ok { "✓" } else { "✗" };
        let short_script = self.script.strip_suffix(".py").unwrap_or(&self.script);
        let duration = if self.elapsed_ms >= 1000 {
            format!("{:.1}s", self.elapsed_ms as f64 / 1000.0)
        } else {
            format!("{}ms", self.elapsed_ms)
        };
        format!("{icon} {short_script} ({duration}) · {}", self.finished_at)
    }
}

#[derive(Clone)]
pub struct ReadyRuntime {
    pub env: RuntimeEnv,
    pub pool: Option<Arc<HotPool>>,
    pub renderer: String,
    pub encoder: String,
}

#[derive(Clone)]
pub enum WorkerPhase {
    Bootstrapping(String),
    Ready(ReadyRuntime),
    Error(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Ready,
    Busy,
    Paused,
    Error,
}

/// Rolling p50 / p95 / max latency summary in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct LatencySnapshot {
    pub p50: u64,
    pub p95: u64,
    pub max: u64,
}

/// Thread-safe worker metrics and rolling 128-sample latency ring buffer.
pub struct RenderMetrics {
    pub active: AtomicUsize,
    pub queued: AtomicUsize,
    pub completed: AtomicU64,
    pub failed: AtomicU64,
    pub timed_out: AtomicU64,
    pub rejected: AtomicU64,
    latencies: Mutex<VecDeque<u64>>,
    last_error: Mutex<Option<String>>,
    started_at: Instant,
}

impl RenderMetrics {
    pub fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            completed: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            timed_out: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            latencies: Mutex::new(VecDeque::with_capacity(LATENCY_WINDOW)),
            last_error: Mutex::new(None),
            started_at: Instant::now(),
        }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub fn record_latency(&self, elapsed_ms: u64) {
        let mut guard = self.latencies.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= LATENCY_WINDOW {
            guard.pop_front();
        }
        guard.push_back(elapsed_ms);
    }

    pub fn latency_snapshot(&self) -> LatencySnapshot {
        let guard = self.latencies.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return LatencySnapshot::default();
        }
        let mut sorted: Vec<u64> = guard.iter().copied().collect();
        drop(guard);
        sorted.sort_unstable();
        let n = sorted.len();
        let p50_idx = (n * 50).div_ceil(100).saturating_sub(1).min(n - 1);
        let p95_idx = (n * 95).div_ceil(100).saturating_sub(1).min(n - 1);
        LatencySnapshot {
            p50: sorted[p50_idx],
            p95: sorted[p95_idx],
            max: sorted[n - 1],
        }
    }

    pub fn set_last_error(&self, err: &str, secret_token: &str) {
        let trimmed_tok = secret_token.trim();
        let mut sanitized = if !trimmed_tok.is_empty() {
            err.replace(trimmed_tok, "[REDACTED]")
        } else {
            err.to_string()
        };
        if sanitized.chars().count() > MAX_LAST_ERROR_CHARS {
            sanitized = sanitized.chars().take(MAX_LAST_ERROR_CHARS).collect();
            sanitized.push('…');
        }
        let mut guard = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(sanitized);
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueReject {
    Draining,
    Paused,
    Shutdown,
    QueueFull,
    Timeout,
}

impl QueueReject {
    pub fn message(self) -> &'static str {
        match self {
            QueueReject::Draining => "worker is draining for shutdown/update",
            QueueReject::Paused => "worker is paused",
            QueueReject::Shutdown => "worker is shutting down",
            QueueReject::QueueFull => "render queue is full",
            QueueReject::Timeout => "timed out waiting for render slot",
        }
    }
}

struct QueueInner {
    in_flight: usize,
    waiting: usize,
}

/// Bounded render slot queue (`max_queue = 2`, 8 s timeout) waking immediately on
/// draining, pause, or shutdown so Vivy can fall back to the VPS without waiting.
pub struct RenderQueue {
    inner: Mutex<QueueInner>,
    cvar: Condvar,
    max_concurrent: usize,
    max_queue: usize,
    wait_timeout: Duration,
}

impl RenderQueue {
    pub fn new(max_concurrent: usize, max_queue: usize, wait_timeout: Duration) -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                in_flight: 0,
                waiting: 0,
            }),
            cvar: Condvar::new(),
            max_concurrent: max_concurrent.max(1),
            max_queue,
            wait_timeout,
        }
    }

    pub fn notify_all(&self) {
        let _guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.cvar.notify_all();
    }

    fn release_slot(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight = guard.in_flight.saturating_sub(1);
        self.cvar.notify_one();
    }
}

pub struct RenderSlotGuard<'a> {
    state: &'a WorkerState,
}

impl Drop for RenderSlotGuard<'_> {
    fn drop(&mut self) {
        self.state.queue.release_slot();
    }
}

pub(crate) struct ActiveRenderGuard<'a> {
    state: &'a WorkerState,
}

impl<'a> ActiveRenderGuard<'a> {
    pub(crate) fn enter(state: &'a WorkerState) -> Self {
        state.metrics.active.fetch_add(1, Ordering::SeqCst);
        Self { state }
    }
}

impl Drop for ActiveRenderGuard<'_> {
    fn drop(&mut self) {
        self.state.metrics.active.fetch_sub(1, Ordering::SeqCst);
        let _guard = self
            .state
            .drain_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.state.drain_cvar.notify_all();
    }
}

pub struct WorkerState {
    pub config: Config,
    pub phase: RwLock<WorkerPhase>,
    pub paused: AtomicBool,
    pub shutdown: AtomicBool,
    pub draining: AtomicBool,
    pub metrics: RenderMetrics,
    recent_jobs: Mutex<VecDeque<JobRecord>>,
    queue: RenderQueue,
    pub(crate) handler_slots: Arc<Semaphore>,
    server_stopped: (Mutex<bool>, Condvar),
    drain_lock: Mutex<()>,
    drain_cvar: Condvar,
}

impl WorkerState {
    pub fn new(config: Config) -> Arc<Self> {
        Self::with_queue_limits(config, MAX_QUEUE_WAITERS, QUEUE_WAIT_TIMEOUT)
    }

    pub fn with_queue_limits(
        config: Config,
        max_queue: usize,
        wait_timeout: Duration,
    ) -> Arc<Self> {
        let slots = config.max_concurrent.max(1);
        Arc::new(Self {
            config,
            phase: RwLock::new(WorkerPhase::Bootstrapping("Starting up…".into())),
            paused: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            metrics: RenderMetrics::new(),
            recent_jobs: Mutex::new(VecDeque::with_capacity(MAX_RECENT_JOBS)),
            queue: RenderQueue::new(slots, max_queue, wait_timeout),
            handler_slots: Arc::new(Semaphore::new(MAX_HANDLER_THREADS)),
            server_stopped: (Mutex::new(false), Condvar::new()),
            drain_lock: Mutex::new(()),
            drain_cvar: Condvar::new(),
        })
    }

    fn unavailable_reason(&self) -> Option<QueueReject> {
        if self.shutdown.load(Ordering::SeqCst) {
            Some(QueueReject::Shutdown)
        } else if self.draining.load(Ordering::SeqCst) {
            Some(QueueReject::Draining)
        } else if self.paused.load(Ordering::SeqCst) {
            Some(QueueReject::Paused)
        } else {
            None
        }
    }

    /// Acquire a bounded render execution slot, waiting up to `queue.wait_timeout` if busy.
    pub fn acquire_render_slot(&self) -> Result<RenderSlotGuard<'_>, QueueReject> {
        if let Some(reason) = self.unavailable_reason() {
            return Err(reason);
        }

        let mut guard = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reason) = self.unavailable_reason() {
            return Err(reason);
        }

        if guard.in_flight < self.queue.max_concurrent {
            guard.in_flight += 1;
            return Ok(RenderSlotGuard { state: self });
        }

        if guard.waiting >= self.queue.max_queue {
            return Err(QueueReject::QueueFull);
        }

        struct WaitingDecrement<'a>(&'a WorkerState);
        impl Drop for WaitingDecrement<'_> {
            fn drop(&mut self) {
                self.0.metrics.queued.fetch_sub(1, Ordering::Relaxed);
            }
        }

        guard.waiting += 1;
        self.metrics.queued.fetch_add(1, Ordering::Relaxed);
        let _wait_metric = WaitingDecrement(self);
        let deadline = Instant::now() + self.queue.wait_timeout;

        loop {
            if let Some(reason) = self.unavailable_reason() {
                guard.waiting = guard.waiting.saturating_sub(1);
                return Err(reason);
            }
            if guard.in_flight < self.queue.max_concurrent {
                guard.waiting = guard.waiting.saturating_sub(1);
                guard.in_flight += 1;
                return Ok(RenderSlotGuard { state: self });
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                guard.waiting = guard.waiting.saturating_sub(1);
                return Err(QueueReject::Timeout);
            };
            let (next_guard, wait_res) = self
                .queue
                .cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if wait_res.timed_out()
                && guard.in_flight >= self.queue.max_concurrent
                && self.unavailable_reason().is_none()
            {
                guard.waiting = guard.waiting.saturating_sub(1);
                return Err(QueueReject::Timeout);
            }
        }
    }

    #[allow(dead_code)]
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if paused {
            self.queue.notify_all();
        }
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Enter draining mode, wake all queued waiters with `503`, and wait up to `timeout`
    /// for in-flight renders to finish. Returns `true` if `active == 0`.
    pub fn begin_drain(&self, timeout: Duration) -> bool {
        self.draining.store(true, Ordering::SeqCst);
        self.queue.notify_all();

        let deadline = Instant::now() + timeout;
        let mut guard = self.drain_lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.metrics.active.load(Ordering::SeqCst) > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, wait_res) = self
                .drain_cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
            if wait_res.timed_out() {
                return self.metrics.active.load(Ordering::SeqCst) == 0;
            }
        }
        true
    }

    /// Clear draining mode (used ONLY when pre-relaunch update recovery re-arms the worker).
    #[allow(dead_code)]
    pub fn clear_drain(&self) {
        self.draining.store(false, Ordering::SeqCst);
        self.queue.notify_all();
    }

    pub fn record_job(&self, record: JobRecord) {
        let mut guard = self.recent_jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_front(record);
        while guard.len() > MAX_RECENT_JOBS {
            guard.pop_back();
        }
    }

    pub fn recent_jobs(&self) -> Vec<JobRecord> {
        let guard = self.recent_jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn set_phase(&self, phase: WorkerPhase) {
        if let Ok(mut guard) = self.phase.write() {
            *guard = phase;
        }
    }

    /// Marks the HTTP server thread as exited so callers waiting before relaunch can proceed.
    pub fn mark_server_stopped(&self) {
        let (lock, cvar) = &self.server_stopped;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    /// Resets the server-stopped flag before respawning `server::run_server` after update failure.
    #[allow(dead_code)]
    pub fn reset_server_stopped(&self) {
        let (lock, _) = &self.server_stopped;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = false;
    }

    /// Waits up to `timeout` for the HTTP server thread to finish and release its TCP port.
    pub fn wait_server_stopped(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.server_stopped;
        let deadline = Instant::now() + timeout;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, wait_res) = cvar
                .wait_timeout(stopped, remaining)
                .unwrap_or_else(|e| e.into_inner());
            stopped = guard;
            if wait_res.timed_out() {
                return *stopped;
            }
        }
        true
    }

    /// Signal shutdown and kill any warm/active Python worker processes.
    pub fn shutdown_pool(&self) {
        self.queue.notify_all();
        if let Ok(guard) = self.phase.read()
            && let WorkerPhase::Ready(rt) = &*guard
            && let Some(pool) = &rt.pool
        {
            pool.shutdown();
        }
    }

    /// Short status string for the system tray menu and tooltip.
    #[allow(dead_code)]
    pub fn status_summary(&self) -> (StatusKind, String) {
        let active = self.metrics.active.load(Ordering::Relaxed);
        let done = self.metrics.completed.load(Ordering::Relaxed);
        let failed = self.metrics.failed.load(Ordering::Relaxed);
        if self.paused.load(Ordering::Relaxed) {
            if active > 0 {
                return (
                    StatusKind::Paused,
                    format!("Paused (finishing {active} active…)"),
                );
            }
            return (StatusKind::Paused, "Paused (VPS fallback active)".into());
        }
        if self.is_draining() {
            if active > 0 {
                return (StatusKind::Busy, format!("Draining ({active} active…)"));
            }
            return (StatusKind::Busy, "Draining (shutting down…)".into());
        }
        let fail_suffix = if failed > 0 {
            format!(" · {failed} failed")
        } else {
            String::new()
        };
        match self.phase.read().ok().as_deref() {
            Some(WorkerPhase::Bootstrapping(msg)) => (StatusKind::Busy, msg.clone()),
            Some(WorkerPhase::Error(err)) => (StatusKind::Error, format!("Error: {err}")),
            Some(WorkerPhase::Ready(rt)) => {
                if active > 0 {
                    (
                        StatusKind::Busy,
                        format!("Rendering ({active} active · {done} done{fail_suffix})"),
                    )
                } else {
                    let noun = if done == 1 { "render" } else { "renders" };
                    (
                        StatusKind::Ready,
                        format!(
                            "Ready ({} · {}) · {done} {noun}{fail_suffix}",
                            rt.renderer, rt.encoder
                        ),
                    )
                }
            }
            None => (StatusKind::Error, "State lock poisoned".into()),
        }
    }
}

pub(crate) struct Semaphore {
    available: Mutex<usize>,
    cvar: Condvar,
}

impl Semaphore {
    pub(crate) fn new(permits: usize) -> Self {
        Self {
            available: Mutex::new(permits),
            cvar: Condvar::new(),
        }
    }

    pub(crate) fn try_acquire_owned(self: &Arc<Self>) -> Option<OwnedSemaphoreGuard> {
        let mut avail = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if *avail == 0 {
            return None;
        }
        *avail -= 1;
        Some(OwnedSemaphoreGuard {
            sem: Arc::clone(self),
        })
    }
}

pub(crate) struct OwnedSemaphoreGuard {
    sem: Arc<Semaphore>,
}

impl Drop for OwnedSemaphoreGuard {
    fn drop(&mut self) {
        let mut avail = self.sem.available.lock().unwrap_or_else(|e| e.into_inner());
        *avail += 1;
        self.sem.cvar.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::thread;

    fn test_cfg(max_concurrent: usize) -> Config {
        Config {
            host: "127.0.0.1".into(),
            port: 0,
            token: "0123456789abcdef0123456789abcdef".into(),
            max_concurrent,
            timeout_secs: 15,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
        }
    }

    #[test]
    fn rolling_latency_computes_percentiles_over_128_samples() {
        let m = RenderMetrics::new();
        assert_eq!(m.latency_snapshot(), LatencySnapshot::default());

        // Push 150 samples (1..=150); ring buffer retains 23..=150 (128 values).
        for ms in 1..=150 {
            m.record_latency(ms);
        }
        let snap = m.latency_snapshot();
        assert_eq!(snap.max, 150);
        // 23..=150 -> 50th percentile index 63 -> 23 + 63 = 86; 95th percentile index 121 -> 23 + 121 = 144.
        assert_eq!(snap.p50, 86);
        assert_eq!(snap.p95, 144);
    }

    #[test]
    fn render_metrics_scrubs_and_truncates_last_error() {
        let m = RenderMetrics::new();
        let secret = "super-secret-token-123456";
        let long_err = format!("failed with {secret}: {}", "x".repeat(300));
        m.set_last_error(&long_err, secret);
        let stored = m.last_error().unwrap();
        assert!(!stored.contains(secret));
        assert!(stored.contains("[REDACTED]"));
        assert!(stored.ends_with('…'));
        assert!(stored.chars().count() <= MAX_LAST_ERROR_CHARS + 1);
    }

    #[test]
    fn render_queue_rejects_overflow_and_wakes_immediately_on_drain() {
        let state = WorkerState::with_queue_limits(test_cfg(1), 1, Duration::from_secs(5));
        let slot1 = state.acquire_render_slot().unwrap();

        // Fill the single queue slot with a waiting thread.
        let st_waiter = Arc::clone(&state);
        let started = Instant::now();
        let waiter = thread::spawn(move || st_waiter.acquire_render_slot().map(|_| ()));

        // Give waiter a moment to enter `waiting`.
        thread::sleep(Duration::from_millis(50));
        assert_eq!(state.metrics.queued.load(Ordering::Relaxed), 1);

        // Next caller exceeds `max_queue = 1` -> immediate QueueFull.
        assert_eq!(
            state.acquire_render_slot().err(),
            Some(QueueReject::QueueFull)
        );

        // `begin_drain` wakes the waiting caller immediately with `Draining`.
        let st_drain = Arc::clone(&state);
        let drain_handle = thread::spawn(move || st_drain.begin_drain(Duration::from_secs(2)));
        assert_eq!(waiter.join().unwrap(), Err(QueueReject::Draining));
        assert!(started.elapsed() < Duration::from_secs(2));

        drop(slot1);
        assert!(drain_handle.join().unwrap());
    }

    #[test]
    fn begin_drain_waits_for_active_renders_to_finish() {
        let state = WorkerState::new(test_cfg(2));
        let active_guard = ActiveRenderGuard::enter(&state);
        assert_eq!(state.metrics.active.load(Ordering::Relaxed), 1);

        let st2 = Arc::clone(&state);
        let handle = thread::spawn(move || st2.begin_drain(Duration::from_secs(2)));

        thread::sleep(Duration::from_millis(80));
        assert!(state.is_draining());
        drop(active_guard);

        assert!(handle.join().unwrap());
        assert_eq!(state.metrics.active.load(Ordering::Relaxed), 0);
        state.clear_drain();
        assert!(!state.is_draining());
    }

    #[test]
    fn recent_jobs_are_bounded_and_status_summary_reports_failed_and_draining_pause() {
        let state = WorkerState::new(test_cfg(2));
        state.set_phase(WorkerPhase::Ready(ReadyRuntime {
            env: RuntimeEnv {
                python_exe: PathBuf::from("python3"),
                scripts_dir: PathBuf::from("."),
                extra_path_dir: None,
                mujoco_version: "4.1.0".into(),
            },
            pool: None,
            renderer: "filament".into(),
            encoder: "h264_amf".into(),
        }));

        state.metrics.completed.store(3, Ordering::Relaxed);
        state.metrics.failed.store(2, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Ready);
        assert!(text.contains("3 renders · 2 failed"), "{text}");

        state.metrics.active.store(1, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Busy);
        assert!(text.contains("1 active · 3 done · 2 failed"), "{text}");

        state.set_paused(true);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Paused);
        assert_eq!(text, "Paused (finishing 1 active…)");

        state.metrics.active.store(0, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Paused);
        assert_eq!(text, "Paused (VPS fallback active)");

        for i in 0..8u64 {
            state.record_job(JobRecord {
                script: format!("job_{i}.py"),
                ok: i % 2 == 0,
                elapsed_ms: 500 + i * 250,
                finished_at: format!("12:00:0{i}"),
            });
        }
        let recent = state.recent_jobs();
        assert_eq!(recent.len(), MAX_RECENT_JOBS);
        assert_eq!(recent[0].script, "job_7.py");
        assert_eq!(recent[5].script, "job_2.py");
        assert!(recent[0].format_label().starts_with("✗ job_7 (2.2s)"));
        assert!(recent[5].format_label().starts_with("✓ job_2 (1.0s)"));
    }
}
