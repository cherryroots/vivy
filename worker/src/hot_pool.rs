//! Persistent pool of hot Python MuJoCo worker processes.
//!
//! Keeping `mujoco_hot_worker.py` processes warm in memory eliminates the
//! ~1.2-1.5s Python + MuJoCo + Filament shader cold-start penalty on every
//! render request, and keeps hardware H.264 encoder probing cached.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Condvar, Mutex, mpsc};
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
        let handshake = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| "hot python worker timed out during startup".to_string())?;

        let info: Value = serde_json::from_str(&handshake)
            .map_err(|e| format!("invalid hot worker handshake '{handshake}': {e}"))?;
        if !info.get("ready").and_then(Value::as_bool).unwrap_or(false) {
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
            .recv_timeout(Duration::from_secs(timeout_secs.max(5)))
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
    in_use: usize,
    max_slots: usize,
}

/// Thread-safe pool of persistent hot Python worker processes.
pub struct HotPool {
    env: RuntimeEnv,
    inner: Mutex<PoolInner>,
    cvar: Condvar,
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
            inner: Mutex::new(PoolInner {
                idle: vec![first],
                in_use: 0,
                max_slots,
            }),
            cvar: Condvar::new(),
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

    /// Execute a render script on a warm Python process (spawning up to
    /// `max_slots` processes on demand, and discarding any broken process).
    pub fn run(&self, script: &str, payload: &Value, timeout_secs: u64) -> Result<Value, String> {
        // Acquire a slot (and an idle hot process if one is available).
        let maybe_proc = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            while inner.in_use >= inner.max_slots {
                inner = self.cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            inner.in_use += 1;
            inner.idle.pop()
        };

        // Always release the slot even if spawning or executing fails.
        struct SlotRelease<'a>(&'a HotPool, Option<HotProcess>);
        impl Drop for SlotRelease<'_> {
            fn drop(&mut self) {
                let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.in_use = inner.in_use.saturating_sub(1);
                if let Some(proc) = self.1.take() {
                    inner.idle.push(proc);
                }
                self.0.cvar.notify_one();
            }
        }

        let mut guard = SlotRelease(self, None);
        let mut proc = match maybe_proc {
            Some(p) => p,
            None => HotProcess::spawn(&self.env)?,
        };

        let res = proc.execute(script, payload, timeout_secs);
        match res {
            Ok(val) => {
                // Keep the healthy hot process in the idle pool for reuse.
                guard.1 = Some(proc);
                Ok(val)
            }
            Err(err) => {
                // Process timed out or died: drop & kill it so the next render spawns fresh.
                log::warn(&format!("Recycling hot Python worker after error: {err}"));
                drop(proc);
                Err(err)
            }
        }
    }

    /// Kill all idle hot Python processes cleanly on app exit.
    pub fn shutdown(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.idle.clear();
    }
}
