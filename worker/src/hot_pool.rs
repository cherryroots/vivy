//! Persistent pool of hot Python MuJoCo worker processes.
//!
//! Keeping `mujoco_hot_worker.py` processes warm in memory eliminates the
//! ~1.2-1.5s Python + MuJoCo + Filament shader cold-start penalty on every
//! render request, and keeps hardware H.264 encoder probing cached.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::bootstrap::{RuntimeEnv, hidden_cmd};
use crate::log;

/// Capabilities reported by a warmed `mujoco_hot_worker.py` process.
#[derive(Debug, Clone)]
pub struct WorkerCapabilities {
    pub renderer: String,
    pub encoder: String,
}

/// Force-kills a worker process and its child tree (such as `ffmpeg`).
pub(crate) fn kill_pid_tree(pid: u32) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn killpg(pgrp: i32, sig: i32) -> i32;
            fn kill(pid: i32, sig: i32) -> i32;
        }
        if let Ok(p) = i32::try_from(pid)
            && p > 0
        {
            const SIGKILL: i32 = 9;
            // SAFETY: `p` is a positive PID owned by this worker pool.
            unsafe {
                let _ = killpg(p, SIGKILL);
                let _ = kill(p, SIGKILL);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = hidden_cmd("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct HotProcess {
    child: Child,
    stdin: ChildStdin,
    lines_rx: mpsc::Receiver<String>,
    caps: WorkerCapabilities,
}

impl HotProcess {
    fn spawn(env: &RuntimeEnv) -> Result<Self, String> {
        let script_path = env.scripts_dir.join("mujoco_hot_worker.py");
        let mut cmd = hidden_cmd(&env.python_exe);
        cmd.arg(&script_path)
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        if let Some(extra_dir) = &env.extra_path_dir {
            let mut paths = vec![extra_dir.clone()];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn hot python worker: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing hot worker stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing hot worker stdout".to_string())?;
        let stderr = child.stderr.take();

        // Drain stderr in the background so Filament/MuJoCo logs never block the pipe.
        if let Some(err_pipe) = stderr {
            thread::spawn(move || {
                let reader = BufReader::new(err_pipe);
                for line in reader.lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        log::info(&format!("[py] {trimmed}"));
                    }
                }
            });
        }

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        // Wait up to 30s for the hot worker's startup handshake line.
        let handshake = match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(line) => line,
            Err(_) => {
                kill_pid_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return Err("hot python worker timed out during startup".to_string());
            }
        };

        let info: Value = match serde_json::from_str(&handshake) {
            Ok(v) => v,
            Err(e) => {
                kill_pid_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("invalid hot worker handshake '{handshake}': {e}"));
            }
        };
        if !info.get("ready").and_then(Value::as_bool).unwrap_or(false) {
            kill_pid_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("hot worker failed startup: {handshake}"));
        }

        let renderer = info
            .get("renderer")
            .and_then(Value::as_str)
            .unwrap_or("opengl")
            .to_string();
        let encoder = info
            .get("encoder")
            .and_then(Value::as_str)
            .unwrap_or("libx264")
            .to_string();

        log::info(&format!(
            "Hot Python worker ready (renderer={renderer}, encoder={encoder})"
        ));

        Ok(Self {
            child,
            stdin,
            lines_rx: rx,
            caps: WorkerCapabilities { renderer, encoder },
        })
    }

    fn execute(
        &mut self,
        script: &str,
        payload: &Value,
        timeout_secs: u64,
    ) -> Result<Value, String> {
        let req_line = serde_json::to_string(&json!({
            "script": script,
            "payload": payload,
        }))
        .map_err(|e| format!("serialize hot request: {e}"))?;

        writeln!(self.stdin, "{req_line}").map_err(|e| format!("write to hot worker: {e}"))?;
        self.stdin
            .flush()
            .map_err(|e| format!("flush hot worker stdin: {e}"))?;

        let reply_line = self
            .lines_rx
            .recv_timeout(Duration::from_secs(timeout_secs.max(1)))
            .map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => {
                    format!("{script} timed out after {timeout_secs}s")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    format!("hot python worker exited unexpectedly during {script}")
                }
            })?;

        serde_json::from_str(&reply_line).map_err(|e| format!("invalid JSON from hot worker: {e}"))
    }

    fn kill(&mut self) {
        kill_pid_tree(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for HotProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

struct PoolInner {
    idle: Vec<HotProcess>,
    active_pids: HashSet<u32>,
    in_use: usize,
    max_slots: usize,
    shutting_down: bool,
}

/// Thread-safe pool of persistent hot Python worker processes.
pub struct HotPool {
    env: RuntimeEnv,
    inner: Arc<Mutex<PoolInner>>,
    cvar: Arc<Condvar>,
    caps: Mutex<WorkerCapabilities>,
}

impl HotPool {
    /// Create a pool and pre-warm 1 hot Python process immediately so the first
    /// render request hits a warm Filament PBR + hardware H.264 session.
    pub fn new_warmed(env: RuntimeEnv, max_slots: usize) -> Result<Self, String> {
        let max_slots = max_slots.max(1);
        let first = HotProcess::spawn(&env)?;
        let caps = first.caps.clone();
        Ok(Self {
            env,
            inner: Arc::new(Mutex::new(PoolInner {
                idle: vec![first],
                active_pids: HashSet::new(),
                in_use: 0,
                max_slots,
                shutting_down: false,
            })),
            cvar: Arc::new(Condvar::new()),
            caps: Mutex::new(caps),
        })
    }

    pub fn capabilities(&self) -> WorkerCapabilities {
        self.caps
            .lock()
            .map(|c| c.clone())
            .unwrap_or(WorkerCapabilities {
                renderer: "unknown".into(),
                encoder: "unknown".into(),
            })
    }

    fn spawn_replacement_bg(&self) {
        let inner = Arc::clone(&self.inner);
        let env = self.env.clone();
        thread::spawn(move || {
            {
                let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.shutting_down || guard.idle.len() + guard.in_use >= guard.max_slots {
                    return;
                }
            }
            match HotProcess::spawn(&env) {
                Ok(proc) => {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.shutting_down && guard.idle.len() + guard.in_use < guard.max_slots {
                        guard.idle.push(proc);
                    } else {
                        drop(guard);
                        drop(proc);
                    }
                }
                Err(e) => {
                    log::warn(&format!("Background hot worker respawn failed: {e}"));
                }
            }
        });
    }

    /// Execute a render script on a warm Python process (spawning up to `max_slots`
    /// processes on demand, dropping & respawning any process that errors or reports
    /// `"fatal": true`).
    pub fn run(&self, script: &str, payload: &Value, timeout_secs: u64) -> Result<Value, String> {
        // Acquire a slot (and an idle hot process if one is available).
        let maybe_proc = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            while !inner.shutting_down && inner.in_use >= inner.max_slots {
                inner = self.cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            if inner.shutting_down {
                return Err("hot worker pool is shutting down".into());
            }
            inner.in_use += 1;
            inner.idle.pop()
        };

        // Always release the slot and deregister active PID even if spawning or executing fails.
        struct SlotRelease<'a>(&'a HotPool, Option<HotProcess>, Option<u32>);
        impl Drop for SlotRelease<'_> {
            fn drop(&mut self) {
                let proc_to_drop = {
                    let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.in_use = inner.in_use.saturating_sub(1);
                    if let Some(pid) = self.2.take() {
                        inner.active_pids.remove(&pid);
                    }
                    let extra = if let Some(proc) = self.1.take() {
                        if inner.shutting_down {
                            Some(proc)
                        } else {
                            inner.idle.push(proc);
                            None
                        }
                    } else {
                        None
                    };
                    self.0.cvar.notify_one();
                    extra
                };
                // Kill outside the lock if pool shut down while we were running.
                drop(proc_to_drop);
            }
        }

        let mut guard = SlotRelease(self, None, None);
        let mut proc = match maybe_proc {
            Some(p) => p,
            None => HotProcess::spawn(&self.env)?,
        };

        let pid = proc.child.id();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.shutting_down {
                drop(inner);
                drop(proc);
                return Err("hot worker pool is shutting down".into());
            }
            inner.active_pids.insert(pid);
            guard.2 = Some(pid);
        }

        let res = proc.execute(script, payload, timeout_secs);
        match res {
            Ok(val) => {
                let is_fatal = val.get("fatal").and_then(Value::as_bool).unwrap_or(false);
                if is_fatal {
                    log::warn(
                        "Dropping poisoned hot Python worker after fatal exception; respawning replacement",
                    );
                    drop(proc);
                    drop(guard);
                    self.spawn_replacement_bg();
                    return Ok(val);
                }
                // Keep the healthy hot process in the idle pool for reuse.
                guard.1 = Some(proc);
                Ok(val)
            }
            Err(err) => {
                // Process timed out or died: drop & kill it so the next render spawns fresh.
                log::warn(&format!("Recycling hot Python worker after error: {err}"));
                drop(proc);
                drop(guard);
                self.spawn_replacement_bg();
                Err(err)
            }
        }
    }

    /// Kill all idle AND active hot Python processes cleanly on shutdown.
    #[allow(dead_code)]
    pub fn shutdown(&self) {
        let (idle_procs, active_pids) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.shutting_down = true;
            let idle = std::mem::take(&mut inner.idle);
            let pids: Vec<u32> = inner.active_pids.iter().copied().collect();
            self.cvar.notify_all();
            (idle, pids)
        };
        drop(idle_procs);
        for pid in active_pids {
            kill_pid_tree(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Instant;

    fn write_mock_hot_worker(dir: &std::path::Path) {
        let script = r#"
import json, os, sys, time
sys.stdout.write(json.dumps({"ready": True, "mujoco": "test", "renderer": "mock", "encoder": "mock"}) + "\n")
sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    mode = req.get("payload", {}).get("mode", "ok")
    if mode == "ok":
        out = {"ok": True, "pid": os.getpid()}
    elif mode == "value_error":
        out = {"ok": False, "error": "bad input"}
    elif mode == "fatal":
        out = {"ok": False, "error": "RuntimeError: poisoned gpu", "fatal": True}
        sys.stdout.write(json.dumps(out) + "\n")
        sys.stdout.flush()
        sys.exit(1)
    elif mode == "sleep":
        time.sleep(30)
        out = {"ok": True, "pid": os.getpid()}
    else:
        out = {"ok": False, "error": "unknown"}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
"#;
        fs::write(dir.join("mujoco_hot_worker.py"), script).unwrap();
    }

    fn mock_env(dir: &std::path::Path) -> RuntimeEnv {
        RuntimeEnv {
            python_exe: PathBuf::from("python3"),
            scripts_dir: dir.to_path_buf(),
            extra_path_dir: None,
            mujoco_version: "test".into(),
        }
    }

    #[test]
    fn recycles_on_fatal_error_but_reuses_on_non_fatal_value_error() {
        let tmp = tempfile::tempdir().unwrap();
        write_mock_hot_worker(tmp.path());
        let pool = HotPool::new_warmed(mock_env(tmp.path()), 1).unwrap();

        let r1 = pool.run("mock.py", &json!({"mode": "ok"}), 5).unwrap();
        let pid1 = r1["pid"].as_u64().unwrap();

        // Non-fatal ValueError keeps the same warm worker alive.
        let r_ve = pool
            .run("mock.py", &json!({"mode": "value_error"}), 5)
            .unwrap();
        assert_eq!(r_ve["ok"], json!(false));
        let r2 = pool.run("mock.py", &json!({"mode": "ok"}), 5).unwrap();
        assert_eq!(r2["pid"].as_u64().unwrap(), pid1);

        // Fatal error drops the poisoned worker so the next run uses a new PID.
        let r_fatal = pool.run("mock.py", &json!({"mode": "fatal"}), 5).unwrap();
        assert_eq!(r_fatal["fatal"], json!(true));

        let r3 = pool.run("mock.py", &json!({"mode": "ok"}), 5).unwrap();
        let pid3 = r3["pid"].as_u64().unwrap();
        assert_ne!(pid3, pid1, "poisoned worker must be replaced");

        pool.shutdown();
    }

    #[test]
    fn shutdown_kills_active_worker_processes() {
        let tmp = tempfile::tempdir().unwrap();
        write_mock_hot_worker(tmp.path());
        let pool = Arc::new(HotPool::new_warmed(mock_env(tmp.path()), 1).unwrap());

        let pool_run = Arc::clone(&pool);
        let started = Instant::now();
        let handle = thread::spawn(move || pool_run.run("mock.py", &json!({"mode": "sleep"}), 30));

        // Wait briefly for the request to be in-flight inside the worker.
        thread::sleep(Duration::from_millis(250));
        pool.shutdown();

        let res = handle.join().unwrap();
        assert!(res.is_err(), "expected shutdown to abort in-flight render");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shutdown should kill active process promptly, took {:?}",
            started.elapsed()
        );
    }
}
