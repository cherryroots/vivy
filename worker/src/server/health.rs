//! Enriched `/health` endpoint and cached GPU adapter detection.

use std::net::TcpStream;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use crate::updater;

use super::http::respond_json;
use super::state::{WorkerPhase, WorkerState};

static GPU_NAME_CACHE: OnceLock<Option<String>> = OnceLock::new();

/// Detect the desktop GPU name once and cache it for the process lifetime.
pub fn detect_gpu_name() -> Option<&'static str> {
    GPU_NAME_CACHE
        .get_or_init(probe_gpu_name_uncached)
        .as_deref()
}

fn probe_gpu_name_uncached() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let out = crate::bootstrap::hidden_cmd("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-CimInstance Win32_VideoController | Select-Object -ExpandProperty Name) -join \"`n\"",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        pick_preferred_gpu_name(&text)
    }

    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(any(target_os = "windows", test))]
fn pick_preferred_gpu_name(raw_lines: &str) -> Option<String> {
    let candidates: Vec<&str> = raw_lines
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let is_virtual = |lower: &str| {
        lower.contains("microsoft basic")
            || lower.contains("virtual")
            || lower.contains("parsec")
            || lower.contains("remote display")
    };
    let is_discrete = |lower: &str| {
        lower.contains("nvidia")
            || lower.contains("geforce")
            || lower.contains("rtx")
            || lower.contains("gtx")
            || lower.contains("quadro")
            || lower.contains("radeon")
            || lower.contains("arc ")
    };

    if let Some(best) = candidates.iter().find(|c| {
        let lower = c.to_ascii_lowercase();
        !is_virtual(&lower) && is_discrete(&lower)
    }) {
        return Some((*best).to_string());
    }

    if let Some(physical) = candidates.iter().find(|c| {
        let lower = c.to_ascii_lowercase();
        !is_virtual(&lower)
    }) {
        return Some((*physical).to_string());
    }

    Some(candidates[0].to_string())
}

pub(crate) fn handle_health(state: &WorkerState, stream: &mut TcpStream, request_id: Option<&str>) {
    let active = state.metrics.active.load(Ordering::Relaxed);
    let queued = state.metrics.queued.load(Ordering::Relaxed);
    let completed = state.metrics.completed.load(Ordering::Relaxed);
    let failed = state.metrics.failed.load(Ordering::Relaxed);
    let timed_out = state.metrics.timed_out.load(Ordering::Relaxed);
    let rejected = state.metrics.rejected.load(Ordering::Relaxed);
    let latency = state.metrics.latency_snapshot();
    let last_error = state.metrics.last_error();
    let recent_jobs = state.tray_recent_jobs();
    let uptime_secs = state.metrics.uptime_secs();
    let gpu = detect_gpu_name();

    let phase_guard = state.phase.read().ok();
    let hot_pool_stats = match phase_guard.as_deref() {
        Some(WorkerPhase::Ready(rt)) => rt.pool.as_ref().map(|p| p.stats()),
        _ => None,
    };

    let common_fields = |mut obj: serde_json::Map<String, Value>| -> Value {
        obj.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
        obj.insert("commit".into(), json!(updater::current_short_sha()));
        obj.insert("uptime_secs".into(), json!(uptime_secs));
        obj.insert("gpu".into(), json!(gpu));
        obj.insert("binary_protocol".into(), json!(true));
        obj.insert("active".into(), json!(active));
        obj.insert("queue".into(), json!(queued));
        obj.insert("queued".into(), json!(queued));
        obj.insert("renders".into(), json!(completed));
        obj.insert("completed".into(), json!(completed));
        obj.insert("failed".into(), json!(failed));
        obj.insert("timed_out".into(), json!(timed_out));
        obj.insert("rejected".into(), json!(rejected));
        obj.insert("latency_ms".into(), json!(latency));
        obj.insert("last_error".into(), json!(last_error));
        obj.insert("recent_jobs".into(), json!(recent_jobs));
        obj.insert("hot_pool_stats".into(), json!(hot_pool_stats));
        Value::Object(obj)
    };

    if state.paused.load(Ordering::Relaxed) {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(false));
        obj.insert("status".into(), json!("paused"));
        respond_json(stream, 503, &common_fields(obj), request_id);
        return;
    }

    if state.is_draining() {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(false));
        obj.insert("status".into(), json!("draining"));
        obj.insert("draining".into(), json!(true));
        respond_json(stream, 503, &common_fields(obj), request_id);
        return;
    }

    match phase_guard.as_deref() {
        Some(WorkerPhase::Ready(rt)) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(true));
            obj.insert("status".into(), json!("ready"));
            obj.insert("mujoco".into(), json!(rt.env.mujoco_version));
            obj.insert("renderer".into(), json!(rt.renderer));
            obj.insert("encoder".into(), json!(rt.encoder));
            obj.insert("hot_pool".into(), json!(rt.pool.is_some()));
            respond_json(stream, 200, &common_fields(obj), request_id);
        }
        Some(WorkerPhase::Bootstrapping(msg)) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(false));
            obj.insert("status".into(), json!("bootstrapping"));
            obj.insert("detail".into(), json!(msg));
            respond_json(stream, 503, &common_fields(obj), request_id);
        }
        Some(WorkerPhase::Error(err)) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(false));
            obj.insert("status".into(), json!("error"));
            obj.insert("error".into(), json!(err));
            respond_json(stream, 503, &common_fields(obj), request_id);
        }
        None => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(false));
            obj.insert("status".into(), json!("error"));
            obj.insert("error".into(), json!("internal error"));
            respond_json(stream, 500, &common_fields(obj), request_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_preferred_gpu_name_favors_discrete_over_virtual() {
        let lines = "Microsoft Basic Display Adapter\nParsec Virtual Display Adapter\nNVIDIA GeForce RTX 4080\n";
        assert_eq!(
            pick_preferred_gpu_name(lines).as_deref(),
            Some("NVIDIA GeForce RTX 4080")
        );

        let igpu_only = "Intel(R) UHD Graphics 770\nMicrosoft Remote Display Adapter\n";
        assert_eq!(
            pick_preferred_gpu_name(igpu_only).as_deref(),
            Some("Intel(R) UHD Graphics 770")
        );

        assert_eq!(pick_preferred_gpu_name("   \n\n"), None);
    }
}
