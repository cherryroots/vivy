//! Multi-threaded HTTP worker server implementing `/health` and `/run`.
//!
//! Speaks the exact same JSON protocol as `scripts/mujoco_remote_worker.py` and
//! `src/util/mujoco.rs`, plus returns HTTP 503 while paused, draining, or
//! bootstrapping so Vivy immediately falls back to local VPS rendering.

mod health;
mod http;
mod run;
mod state;

use std::io::BufReader;
use std::net::{
    Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener, TcpStream,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use serde_json::json;

use crate::log;

pub use health::detect_gpu_name;
pub use state::{ReadyRuntime, WorkerPhase, WorkerState};

#[cfg_attr(not(target_os = "windows"), allow(unused_imports))]
pub use state::{JobRecord, StatusKind};

#[allow(unused_imports)]
pub use crate::hot_pool::HotPoolStats;

#[allow(unused_imports)]
pub use state::{ActiveJob, ActiveJobView, JobStatus, LatencySnapshot, RenderMetrics};

/// Bind and run the HTTP server until `state.shutdown` becomes `true`.
pub fn run_server(state: Arc<WorkerState>) -> Result<(), String> {
    struct StopSignal(Arc<WorkerState>);
    impl Drop for StopSignal {
        fn drop(&mut self) {
            self.0.mark_server_stopped();
        }
    }
    let _stop = StopSignal(Arc::clone(&state));

    let bind = state.config.bind_addr();
    let listener = TcpListener::bind(&bind).map_err(|e| format!("failed to bind {bind}: {e}"))?;
    log::info(&format!("HTTP worker listening on http://{bind}"));
    serve_loop(listener, state, http::BODY_READ_TIMEOUT);
    log::info("HTTP worker stopped");
    Ok(())
}

/// Briefly connect to the server's loopback wake address so a blocking `accept()` exits immediately.
pub(crate) fn wake_server(state: &WorkerState) {
    let Some(addr) = state.listen_addr() else {
        return;
    };
    let target = match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, v4.port()))
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, v6.port(), 0, 0))
        }
        other => other,
    };
    let _ = TcpStream::connect_timeout(&target, Duration::from_millis(200));
}

fn serve_loop(listener: TcpListener, state: Arc<WorkerState>, body_read_timeout: Duration) {
    if let Ok(addr) = listener.local_addr() {
        state.set_listen_addr(addr);
    }

    while !state.shutdown.load(Ordering::SeqCst) {
        let stream = match listener.accept() {
            Ok((stream, _addr)) => stream,
            Err(e) => {
                if state.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                log::warn(&format!("HTTP accept error: {e}"));
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };

        if state.shutdown.load(Ordering::SeqCst) {
            drop(stream);
            break;
        }

        let _ = stream.set_read_timeout(Some(http::HEADER_READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(http::WRITE_TIMEOUT));

        let Some(permit) = state.handler_slots.try_acquire_owned() else {
            // Never block the accept loop waiting on a slow client to drain a 503 response.
            let mut s = stream;
            let _ = s.set_nonblocking(true);
            let _ = http::respond_json_best_effort(
                &mut s,
                503,
                &json!({ "ok": false, "error": "too many concurrent connections" }),
            );
            continue;
        };

        let st = Arc::clone(&state);
        thread::spawn(move || {
            let _permit = permit;
            handle_connection(st, stream, body_read_timeout);
        });
    }
}

fn handle_connection(state: Arc<WorkerState>, stream: TcpStream, body_read_timeout: Duration) {
    let mut reader = BufReader::new(stream);
    let parsed = match http::read_http_headers(&mut reader) {
        Ok(p) => p,
        Err((status, msg)) => {
            let req_id = http::random_request_id();
            http::respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(&req_id),
            );
            return;
        }
    };

    let req_id = http::extract_request_id(&parsed);

    if parsed.method == "GET" && parsed.path == "/health" {
        health::handle_health(&state, reader.get_mut(), Some(&req_id));
        return;
    }

    if parsed.method == "POST" && parsed.path == "/run" {
        run::handle_run(&state, &parsed, &mut reader, body_read_timeout, &req_id);
        return;
    }

    if parsed.method == "POST" && parsed.path == "/run-bin" {
        run::handle_run_bin(&state, &parsed, &mut reader, body_read_timeout, &req_id);
        return;
    }

    http::respond_json(
        reader.get_mut(),
        404,
        &json!({ "ok": false, "error": "not found" }),
        Some(&req_id),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::RuntimeEnv;
    use crate::config::Config;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use std::fs;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::time::Instant;

    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn test_state(token: &str) -> Arc<WorkerState> {
        WorkerState::new(Config {
            host: "127.0.0.1".into(),
            port: 0,
            token: token.into(),
            max_concurrent: 2,
            timeout_secs: 15,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        })
    }

    fn ready_runtime(scripts_dir: PathBuf) -> ReadyRuntime {
        ReadyRuntime {
            env: RuntimeEnv {
                python_exe: crate::test_python_exe(),
                scripts_dir,
                extra_path_dir: None,
                mujoco_version: "4.1.0".into(),
            },
            pool: None,
            renderer: "filament".into(),
            encoder: "h264_amf".into(),
        }
    }

    fn spawn_test_server(
        state: Arc<WorkerState>,
        body_timeout: Duration,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || {
            serve_loop(listener, Arc::clone(&st), body_timeout);
            st.mark_server_stopped();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn health_and_auth_endpoints_preserve_010_and_emit_enriched_schema() {
        let state = test_state(TEST_TOKEN);
        let (base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);

        // Bootstrapping -> 503 with enriched schema
        let resp = ureq::get(&format!("{base}/health"))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap();
        assert_eq!(resp.status(), 503);
        let body: serde_json::Value =
            serde_json::from_str(&resp.into_body().read_to_string().unwrap()).unwrap();
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["status"], json!("bootstrapping"));
        assert_eq!(body["version"], json!(env!("CARGO_PKG_VERSION")));
        assert!(body.get("uptime_secs").is_some());
        assert!(body.get("latency_ms").is_some());

        // Ready -> 200
        assert_eq!(state.status_summary().0, StatusKind::Busy);
        state.set_phase(WorkerPhase::Ready(ready_runtime(PathBuf::from("."))));
        assert_eq!(state.status_summary().0, StatusKind::Ready);
        let resp = ureq::get(&format!("{base}/health")).call().unwrap();
        assert_eq!(resp.status(), 200);
        let ready_body: serde_json::Value =
            serde_json::from_str(&resp.into_body().read_to_string().unwrap()).unwrap();
        assert_eq!(ready_body["ok"], json!(true));
        assert_eq!(ready_body["status"], json!("ready"));
        assert_eq!(ready_body["mujoco"], json!("4.1.0"));
        assert_eq!(ready_body["renderer"], json!("filament"));
        assert_eq!(ready_body["encoder"], json!("h264_amf"));
        assert_eq!(ready_body["hot_pool"], json!(false));
        assert_eq!(ready_body["version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(ready_body["binary_protocol"], json!(true));
        assert_eq!(ready_body["queue"], json!(0));
        assert_eq!(ready_body["rejected"], json!(0));

        // Paused -> 503
        state.set_paused(true);
        assert_eq!(state.status_summary().0, StatusKind::Paused);
        let resp = ureq::get(&format!("{base}/health"))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap();
        assert_eq!(resp.status(), 503);
        state.set_paused(false);

        // Unauthorized /run -> 401
        let resp = ureq::post(&format!("{base}/run"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "mujoco_dice.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Disallowed script -> 400
        let resp = ureq::post(&format!("{base}/run"))
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "evil.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 400);

        state.request_shutdown();
        assert!(state.wait_server_stopped(Duration::from_secs(5)));
        let _ = handle.join();
    }

    #[test]
    fn empty_token_server_rejects_run_requests() {
        let state = test_state("");
        state.set_phase(WorkerPhase::Ready(ready_runtime(PathBuf::from("."))));
        let (base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);

        let resp = ureq::post(&format!("{base}/run"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "mujoco_dice.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 401);

        state.request_shutdown();
        let _ = handle.join();
    }

    #[test]
    fn slow_request_body_hits_socket_read_timeout() {
        let state = test_state(TEST_TOKEN);
        state.set_phase(WorkerPhase::Ready(ready_runtime(PathBuf::from("."))));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || serve_loop(listener, st, Duration::from_millis(300)));

        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let partial = format!(
            "POST /run HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Length: 100\r\n\r\n{{\"script\":"
        );
        sock.write_all(partial.as_bytes()).unwrap();
        sock.flush().unwrap();

        let mut resp = String::new();
        let _ = sock.read_to_string(&mut resp);
        assert!(
            resp.starts_with("HTTP/1.1 408"),
            "expected 408 Request Timeout for stalled body, got: {resp:?}"
        );

        state.request_shutdown();
        let _ = handle.join();
    }

    #[test]
    fn end_to_end_run_stages_input_returns_base64_output_and_echoes_request_id() {
        let tmp = tempfile::tempdir().unwrap();
        // Write a mock `mujoco_render.py` script in temp scripts_dir.
        fs::write(
            tmp.path().join("mujoco_render.py"),
            r#"
import json, sys
req = json.load(sys.stdin)
with open(req["input_files"][0], "rb") as f:
    in_bytes = f.read()
with open(req["output_png"], "wb") as f:
    f.write(in_bytes + b"-rendered")
sys.stdout.write(json.dumps({"ok": True, "frames": 1}) + "\n")
sys.stdout.flush()
"#,
        )
        .unwrap();

        let state = test_state(TEST_TOKEN);
        state.set_phase(WorkerPhase::Ready(ready_runtime(tmp.path().to_path_buf())));
        let (base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);

        let resp = ureq::post(&format!("{base}/run"))
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .header("X-Request-Id", "trace_e2e-42!!")
            .content_type("application/json")
            .send(
                json!({
                    "script": "mujoco_render.py",
                    "input_files": {
                        "in_0.png": BASE64.encode(b"hello-frame")
                    },
                    "output_keys": ["output_png"],
                    "payload": {
                        "input_files": ["@input:in_0.png"],
                        "output_png": "frame.png"
                    }
                })
                .to_string(),
            )
            .unwrap();

        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get("X-Request-Id")
                .and_then(|v| v.to_str().ok()),
            Some("trace_e2e-42")
        );
        let body: serde_json::Value =
            serde_json::from_str(&resp.into_body().read_to_string().unwrap()).unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["result"]["frames"], json!(1));
        let out_b64 = body["files"]["output_png"].as_str().unwrap();
        assert_eq!(BASE64.decode(out_b64).unwrap(), b"hello-frame-rendered");
        assert_eq!(state.metrics.completed.load(Ordering::Relaxed), 1);
        assert!(state.active_jobs().is_empty());

        let jobs = state.recent_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].request_id, "trace_e2e-42");
        assert_eq!(jobs[0].status, JobStatus::Ok);
        assert_eq!(jobs[0].output_files, 1);
        assert_eq!(jobs[0].backend, "cold");
        assert_eq!(jobs[0].error, None);

        state.request_shutdown();
        let _ = handle.join();
    }

    #[test]
    fn health_caps_recent_jobs_at_six_and_failed_run_redacts_token_in_job_record() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("mujoco_render.py"),
            format!(
                r#"
import json, sys
_ = json.load(sys.stdin)
sys.stdout.write(json.dumps({{"ok": False, "error": "leaked {tok} while rendering"}}) + "\n")
sys.stdout.flush()
"#,
                tok = TEST_TOKEN
            ),
        )
        .unwrap();

        let state = test_state(TEST_TOKEN);
        state.set_phase(WorkerPhase::Ready(ready_runtime(tmp.path().to_path_buf())));
        let (base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);

        // Execute 8 failing renders so recent_jobs() has 8 entries while /health returns 6.
        for i in 0..8 {
            let resp = ureq::post(&format!("{base}/run"))
                .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .header("X-Request-Id", &format!("fail-{i}"))
                .content_type("application/json")
                .send(json!({"script": "mujoco_render.py", "payload": {}}).to_string())
                .unwrap();
            assert_eq!(resp.status(), 200);
        }

        assert_eq!(state.recent_jobs().len(), 8);
        assert!(state.active_jobs().is_empty());
        let latest = &state.recent_jobs()[0];
        assert_eq!(latest.request_id, "fail-7");
        assert_eq!(latest.status, JobStatus::Failed);
        assert_eq!(latest.output_files, 0);
        assert_eq!(latest.backend, "cold");
        let err_msg = latest.error.as_deref().unwrap();
        assert!(!err_msg.contains(TEST_TOKEN));
        assert!(err_msg.contains("[REDACTED]"));

        let health_resp = ureq::get(&format!("{base}/health")).call().unwrap();
        assert_eq!(health_resp.status(), 200);
        let body: serde_json::Value =
            serde_json::from_str(&health_resp.into_body().read_to_string().unwrap()).unwrap();
        let health_jobs = body["recent_jobs"].as_array().unwrap();
        assert_eq!(health_jobs.len(), 6);
        assert_eq!(health_jobs[0]["request_id"], json!("fail-7"));
        assert_eq!(health_jobs[0]["ok"], json!(false));

        state.request_shutdown();
        let _ = handle.join();
    }

    #[test]
    fn queue_full_and_graceful_drain_reject_new_requests_with_503() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("mujoco_render.py"),
            r#"
import json, sys, time
_ = json.load(sys.stdin)
time.sleep(0.35)
sys.stdout.write(json.dumps({"ok": True}) + "\n")
sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = Config {
            host: "127.0.0.1".into(),
            port: 0,
            token: TEST_TOKEN.into(),
            max_concurrent: 1,
            timeout_secs: 15,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        };
        cfg.normalize();
        // 1 concurrent slot + 1 queue slot => 3rd concurrent request gets fast 503.
        let state = WorkerState::with_queue_limits(cfg, 1, Duration::from_secs(5));
        state.set_phase(WorkerPhase::Ready(ready_runtime(tmp.path().to_path_buf())));
        let (base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);

        let body_str = json!({
            "script": "mujoco_render.py",
            "payload": {}
        })
        .to_string();

        let b1 = base.clone();
        let p1 = body_str.clone();
        let t1 = thread::spawn(move || {
            ureq::post(&format!("{b1}/run"))
                .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .content_type("application/json")
                .config()
                .http_status_as_error(false)
                .build()
                .send(p1)
                .unwrap()
                .status()
        });

        // Wait until first render is active.
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.metrics.active.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state.metrics.active.load(Ordering::Relaxed), 1);

        // Start a 2nd request that occupies the single queue slot.
        let b2 = base.clone();
        let p2 = body_str.clone();
        let t2 = thread::spawn(move || {
            ureq::post(&format!("{b2}/run"))
                .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .content_type("application/json")
                .config()
                .http_status_as_error(false)
                .build()
                .send(p2)
                .unwrap()
                .status()
        });

        let q_deadline = Instant::now() + Duration::from_secs(3);
        while state.metrics.queued.load(Ordering::Relaxed) == 0 && Instant::now() < q_deadline {
            thread::sleep(Duration::from_millis(10));
        }

        // 3rd request overflows queue -> fast 503.
        let resp3 = ureq::post(&format!("{base}/run"))
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(body_str)
            .unwrap();
        assert_eq!(resp3.status(), 503);

        // Begin graceful drain while t1 is active and t2 is queued:
        // t1 must finish 200 OK, t2 wakes immediately with 503, and `/health` reports draining (503).
        let st_drain = Arc::clone(&state);
        let drain_thread = thread::spawn(move || st_drain.begin_drain(Duration::from_secs(5)));
        thread::sleep(Duration::from_millis(30));
        let health_draining = ureq::get(&format!("{base}/health"))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap();
        assert_eq!(health_draining.status(), 503);
        let hd_json: serde_json::Value =
            serde_json::from_str(&health_draining.into_body().read_to_string().unwrap()).unwrap();
        assert_eq!(hd_json["status"], json!("draining"));
        assert_eq!(hd_json["draining"], json!(true));

        assert_eq!(t1.join().unwrap(), 200);
        assert_eq!(t2.join().unwrap(), 503);
        assert!(drain_thread.join().unwrap());
        assert!(state.metrics.rejected.load(Ordering::Relaxed) >= 2);

        state.request_shutdown();
        let _ = handle.join();
    }

    #[test]
    fn post_run_validates_body_headers_before_queue_admission() {
        let state = test_state(TEST_TOKEN);
        state.set_phase(WorkerPhase::Ready(ready_runtime(PathBuf::from("."))));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || serve_loop(listener, st, http::BODY_READ_TIMEOUT));

        // Missing Content-Length and Transfer-Encoding -> 411 before queue admission
        let mut sock1 = TcpStream::connect(addr).unwrap();
        sock1
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(
            sock1,
            "POST /run HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TEST_TOKEN}\r\nX-Request-Id: hdr-411\r\n\r\n"
        )
        .unwrap();
        sock1.flush().unwrap();
        let mut r1 = String::new();
        let _ = sock1.read_to_string(&mut r1);
        assert!(r1.starts_with("HTTP/1.1 411"), "got: {r1:?}");
        assert!(r1.contains("X-Request-Id: hdr-411"));

        // Content-Length: 0 -> 413 before queue admission
        let mut sock2 = TcpStream::connect(addr).unwrap();
        sock2
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(
            sock2,
            "POST /run HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        sock2.flush().unwrap();
        let mut r2 = String::new();
        let _ = sock2.read_to_string(&mut r2);
        assert!(r2.starts_with("HTTP/1.1 413"), "got: {r2:?}");
        assert_eq!(state.metrics.rejected.load(Ordering::Relaxed), 0);

        state.request_shutdown();
        let _ = handle.join();
    }

    fn encode_vvw1_frame(meta: &serde_json::Value, files: &[(&str, &[u8])]) -> Vec<u8> {
        let meta_bytes = serde_json::to_vec(meta).unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(&run::VVW1_MAGIC);
        out.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&meta_bytes);
        out.extend_from_slice(&(files.len() as u32).to_le_bytes());
        for (k, data) in files {
            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    fn decode_vvw1_frame(bytes: &[u8]) -> (serde_json::Value, Vec<(String, Vec<u8>)>) {
        assert!(bytes.len() >= 12);
        assert_eq!(&bytes[..4], &run::VVW1_MAGIC);
        let mut pos = 4;
        let meta_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let meta: serde_json::Value = serde_json::from_slice(&bytes[pos..pos + meta_len]).unwrap();
        pos += meta_len;
        let file_count = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let key_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            let key = String::from_utf8(bytes[pos..pos + key_len].to_vec()).unwrap();
            pos += key_len;
            let data_len = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap()) as usize;
            pos += 8;
            files.push((key, bytes[pos..pos + data_len].to_vec()));
            pos += data_len;
        }
        assert_eq!(pos, bytes.len());
        (meta, files)
    }

    #[test]
    fn blocking_accept_wakes_and_exits_promptly_on_request_shutdown() {
        let state = test_state(TEST_TOKEN);
        let (_base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);
        thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        state.request_shutdown();
        assert!(state.wait_server_stopped(Duration::from_millis(500)));
        handle.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "blocking accept shutdown took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn run_bin_round_trip_streams_multi_mb_empty_files_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("mujoco_render.py"),
            r#"
import json, sys
req = json.load(sys.stdin)
mode = req.get("mode", "ok")
if mode == "err":
    sys.stdout.write(json.dumps({"ok": False, "error": "bad scene"}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
with open(req["input_files"][0], "rb") as f:
    in0 = f.read()
with open(req["input_files"][1], "rb") as f:
    in1 = f.read()
with open(req["output_file"], "wb") as f:
    f.write(in0 + b"-BIN")
with open(req["preview_png"], "wb") as f:
    f.write(in1)
sys.stdout.write(json.dumps({"ok": True, "in0_len": len(in0), "in1_len": len(in1)}) + "\n")
sys.stdout.flush()
"#,
        )
        .unwrap();

        let state = test_state(TEST_TOKEN);
        state.set_phase(WorkerPhase::Ready(ready_runtime(tmp.path().to_path_buf())));
        let (base, handle) = spawn_test_server(Arc::clone(&state), http::BODY_READ_TIMEOUT);

        // 1. Multi-MB input + empty (0-byte) input & output files round-trip
        let big_in = vec![0x5Au8; 2 * 1024 * 1024 + 123];
        let frame = encode_vvw1_frame(
            &json!({
                "script": "mujoco_render.py",
                "output_keys": ["output_file", "preview_png"],
                "payload": {
                    "mode": "ok",
                    "input_files": ["@input:in_0.bin", "@input:in_1.png"],
                    "output_file": "out.bin",
                    "preview_png": "empty.png"
                }
            }),
            &[("in_0.bin", &big_in), ("in_1.png", b"")],
        );
        let resp = ureq::post(&format!("{base}/run-bin"))
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .header("X-Request-Id", "bin-e2e-1")
            .content_type("application/octet-stream")
            .send(&frame[..])
            .unwrap();
        assert_eq!(resp.status(), 200);
        let resp_bytes = resp.into_body().read_to_vec().unwrap();
        let (meta, out_files) = decode_vvw1_frame(&resp_bytes);
        assert_eq!(meta["ok"], json!(true));
        assert_eq!(meta["result"]["in0_len"], json!(big_in.len()));
        assert_eq!(meta["result"]["in1_len"], json!(0));
        assert_eq!(out_files.len(), 2);
        assert_eq!(out_files[0].0, "output_file");
        assert_eq!(out_files[0].1.len(), big_in.len() + 4);
        assert!(out_files[0].1.ends_with(b"-BIN"));
        assert_eq!(out_files[1].0, "preview_png");
        assert!(out_files[1].1.is_empty());

        // 2. Script error returns HTTP 200 VVW1 frame with ok=false and increments failed
        let err_frame = encode_vvw1_frame(
            &json!({
                "script": "mujoco_render.py",
                "output_keys": [],
                "payload": {"mode": "err"}
            }),
            &[],
        );
        let err_resp = ureq::post(&format!("{base}/run-bin"))
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .content_type("application/octet-stream")
            .send(&err_frame[..])
            .unwrap();
        assert_eq!(err_resp.status(), 200);
        let (err_meta, err_files) = decode_vvw1_frame(&err_resp.into_body().read_to_vec().unwrap());
        assert_eq!(err_meta["ok"], json!(false));
        assert_eq!(err_meta["error"], json!("bad scene"));
        assert!(err_files.is_empty());

        // 3. Bad magic returns 400 JSON
        let bad_magic = b"NOPE\x02\x00\x00\x00{}";
        let bad_resp = ureq::post(&format!("{base}/run-bin"))
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .content_type("application/octet-stream")
            .config()
            .http_status_as_error(false)
            .build()
            .send(&bad_magic[..])
            .unwrap();
        assert_eq!(bad_resp.status(), 400);

        // 4. Chunked Transfer-Encoding on /run-bin rejected with 411
        let addr = state.listen_addr().unwrap();
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(
            sock,
            "POST /run-bin HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TEST_TOKEN}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        )
        .unwrap();
        sock.flush().unwrap();
        let mut raw_resp = String::new();
        let _ = sock.read_to_string(&mut raw_resp);
        assert!(raw_resp.starts_with("HTTP/1.1 411"), "got: {raw_resp:?}");

        state.request_shutdown();
        let _ = handle.join();
    }
}
