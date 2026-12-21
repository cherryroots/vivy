//! Cross-platform IPC request parsing, command execution, and JS script formatting.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{self, Config};
use crate::log;
use crate::server::WorkerState;
use crate::ui::protocol::{UiContext, UiPushPayload};
use crate::updater::{self, StagedUpdate, UpdateState, UpdateStatus};

pub trait PlatformBridge: Send + Sync {
    fn is_run_on_startup(&self) -> bool;
    fn set_run_on_startup(&self, enabled: bool) -> Result<(), String>;
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String>;
    fn open_path(&self, path: &Path, is_dir: bool);
    fn apply_staged_update(
        &self,
        state: &Arc<WorkerState>,
        updates: &Arc<UpdateState>,
        staged: StagedUpdate,
    ) -> Result<bool, String>;
    fn request_restart(&self, state: Arc<WorkerState>);
    fn request_quit(&self, state: Arc<WorkerState>);
    fn notify_paused_changed(&self, paused: bool);
    fn notify_startup_changed(&self, enabled: bool);
    fn notify_push_needed(&self);
    fn send_async_reply(&self, req_id: u64, result: UiActionResult);
}

#[derive(Debug, Deserialize)]
pub struct IpcRequest {
    pub id: u64,
    #[serde(flatten)]
    pub command: UiCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenPathKind {
    DataDir,
    LogFile,
    ConfigFile,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum UiCommand {
    Ready,
    SetPaused { paused: bool },
    SetRunOnStartup { enabled: bool },
    CopyText { text: String, label: String },
    CopyVpsEnv,
    CopyEndpoint,
    SaveConfig { config: Config, restart: bool },
    DetectTailscaleIp,
    GenerateToken,
    CheckUpdates,
    InstallUpdate,
    RecycleHotPool,
    ClearLogView,
    OpenPath { kind: OpenPathKind },
    RestartWorker,
    QuitWorker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiActionResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toast: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

impl UiActionResult {
    pub fn ok(toast: Option<impl Into<String>>, payload: Option<serde_json::Value>) -> Self {
        Self {
            ok: true,
            toast: toast.map(Into::into),
            payload,
        }
    }

    pub fn err(toast: impl Into<String>) -> Self {
        Self {
            ok: false,
            toast: Some(toast.into()),
            payload: None,
        }
    }
}

struct AtomicFlagReset(Arc<AtomicBool>, Arc<WorkerState>);

impl Drop for AtomicFlagReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
        self.1.bump_state_rev();
    }
}

pub fn parse_ipc_request(raw: &str) -> Result<IpcRequest, String> {
    serde_json::from_str::<IpcRequest>(raw).map_err(|e| format!("invalid IPC request: {e}"))
}

pub fn format_reply_script(req_id: u64, result: &UiActionResult) -> String {
    let json = serde_json::to_string(result)
        .unwrap_or_else(|_| r#"{"ok":false,"toast":"Serialization error"}"#.to_string());
    format!("window.__vivyReply({req_id}, {json});")
}

pub fn format_push_script(payload: &UiPushPayload) -> String {
    let json = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_string());
    format!("window.__vivyPush({json});")
}

pub fn execute_command(
    ctx: &Arc<UiContext>,
    bridge: &Arc<dyn PlatformBridge>,
    req_id: u64,
    cmd: UiCommand,
) -> Option<UiActionResult> {
    match cmd {
        UiCommand::Ready => {
            let payload = ctx.build_initial_payload(bridge.is_run_on_startup());
            match serde_json::to_value(&payload) {
                Ok(v) => Some(UiActionResult::ok(None::<String>, Some(v))),
                Err(e) => Some(UiActionResult::err(format!(
                    "Failed to serialize initial UI payload: {e}"
                ))),
            }
        }
        UiCommand::SetPaused { paused } => {
            ctx.state.set_paused(paused);
            log::info(if paused {
                "Worker paused by user (Vivy will fall back to VPS)"
            } else {
                "Worker resumed by user"
            });
            bridge.notify_paused_changed(paused);
            bridge.notify_push_needed();
            Some(UiActionResult::ok(
                Some(if paused {
                    "Worker paused (VPS fallback active)"
                } else {
                    "Worker resumed"
                }),
                None,
            ))
        }
        UiCommand::SetRunOnStartup { enabled } => match bridge.set_run_on_startup(enabled) {
            Ok(()) => {
                ctx.state.bump_state_rev();
                log::info(&format!("Run on Windows startup set to {enabled}"));
                bridge.notify_startup_changed(enabled);
                bridge.notify_push_needed();
                Some(UiActionResult::ok(
                    Some(if enabled {
                        "Enabled Run on Windows startup"
                    } else {
                        "Disabled Run on Windows startup"
                    }),
                    None,
                ))
            }
            Err(e) => {
                log::warn(&format!("Failed to update Run on startup: {e}"));
                Some(UiActionResult::err(e))
            }
        },
        UiCommand::CopyText { text, label } => match bridge.copy_to_clipboard(&text) {
            Ok(()) => Some(UiActionResult::ok(
                Some(format!("Copied {label} to clipboard")),
                None,
            )),
            Err(e) => Some(UiActionResult::err(e)),
        },
        UiCommand::CopyVpsEnv => {
            match bridge.copy_to_clipboard(&ctx.state.config.vps_env_snippet()) {
                Ok(()) => {
                    log::info("Copied VPS .env lines to clipboard");
                    Some(UiActionResult::ok(
                        Some("Copied VPS .env lines to clipboard"),
                        None,
                    ))
                }
                Err(e) => Some(UiActionResult::err(e)),
            }
        }
        UiCommand::CopyEndpoint => match bridge.copy_to_clipboard(&ctx.state.config.base_url()) {
            Ok(()) => {
                log::info("Copied worker endpoint URL to clipboard");
                Some(UiActionResult::ok(
                    Some("Copied worker endpoint URL to clipboard"),
                    None,
                ))
            }
            Err(e) => Some(UiActionResult::err(e)),
        },
        UiCommand::SaveConfig {
            mut config,
            restart,
        } => {
            config.trim_fields();
            if let Err(e) = config.validate() {
                return Some(UiActionResult::err(e));
            }
            if let Err(e) = config::save(&ctx.config_path, &config) {
                return Some(UiActionResult::err(e));
            }

            {
                let mut guard = ctx.saved_config.lock().unwrap_or_else(|e| e.into_inner());
                *guard = config.clone();
            }
            ctx.state.set_auto_update(config.auto_update);
            ctx.state.bump_config_rev();
            let restart_required = config.structural_differs_from(&ctx.state.config);

            if restart {
                let toast = if !ctx.shutting_down.swap(true, Ordering::SeqCst) {
                    log::info("Config saved; restarting worker to apply changes…");
                    bridge.request_restart(Arc::clone(&ctx.state));
                    "Saved config.toml — restarting worker…"
                } else {
                    "Saved config.toml (restart already in progress)"
                };
                bridge.notify_push_needed();
                return Some(UiActionResult::ok(
                    Some(toast),
                    Some(json!({ "restart_required": restart_required })),
                ));
            }

            bridge.notify_push_needed();
            let toast = if restart_required {
                "Saved config.toml (restart worker to apply)"
            } else {
                "Saved config.toml"
            };
            Some(UiActionResult::ok(
                Some(toast),
                Some(json!({ "restart_required": restart_required })),
            ))
        }
        UiCommand::DetectTailscaleIp => {
            let bridge = Arc::clone(bridge);
            thread::spawn(move || {
                let res = match config::detect_tailscale_ipv4() {
                    Some(ip) => UiActionResult::ok(
                        Some(format!("Detected Tailscale IP: {ip}")),
                        Some(json!({ "ip": ip })),
                    ),
                    None => {
                        UiActionResult::err("Could not detect a Tailscale 100.x.y.z IPv4 address")
                    }
                };
                bridge.send_async_reply(req_id, res);
            });
            None
        }
        UiCommand::GenerateToken => match config::generate_token() {
            Ok(token) => Some(UiActionResult::ok(
                Some("Generated new Bearer token (save config to apply)"),
                Some(json!({ "token": token })),
            )),
            Err(e) => Some(UiActionResult::err(e)),
        },
        UiCommand::CheckUpdates => {
            if ctx.installing_update.load(Ordering::SeqCst) {
                return Some(UiActionResult::err(
                    "Update installation already in progress",
                ));
            }
            if ctx
                .checking_updates
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return Some(UiActionResult::err("Update check already in progress"));
            }

            let guard = AtomicFlagReset(Arc::clone(&ctx.checking_updates), Arc::clone(&ctx.state));
            ctx.state.bump_state_rev();
            bridge.notify_push_needed();
            let ctx = Arc::clone(ctx);
            let bridge = Arc::clone(bridge);

            thread::spawn(move || {
                let res = match updater::check_for_update() {
                    Ok(Some(manifest)) => {
                        let sha = manifest.short_sha.clone();
                        log::info(&format!("Update available: {sha}"));
                        ctx.updates.set(UpdateStatus::Available(manifest));
                        UiActionResult::ok(Some(format!("Update available: {sha}")), None)
                    }
                    Ok(None) => {
                        log::info("Already running latest Vivy Worker release");
                        ctx.updates.set(UpdateStatus::UpToDate);
                        UiActionResult::ok(Some("Already running the latest release"), None)
                    }
                    Err(e) => {
                        log::warn(&format!("Update check failed: {e}"));
                        ctx.updates.set(UpdateStatus::Failed);
                        UiActionResult::err(format!("Update check failed: {e}"))
                    }
                };
                drop(guard);
                bridge.notify_push_needed();
                bridge.send_async_reply(req_id, res);
            });
            None
        }
        UiCommand::InstallUpdate => {
            let manifest = match ctx.updates.get() {
                UpdateStatus::Available(m) => m,
                UpdateStatus::Installing(_) => {
                    return Some(UiActionResult::err(
                        "Update installation already in progress",
                    ));
                }
                _ => {
                    return Some(UiActionResult::err(
                        "No verified update is currently available",
                    ));
                }
            };
            if ctx.shutting_down.load(Ordering::SeqCst) {
                return Some(UiActionResult::err("Worker is shutting down"));
            }
            if ctx
                .installing_update
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return Some(UiActionResult::err(
                    "Update installation already in progress",
                ));
            }

            let guard = AtomicFlagReset(Arc::clone(&ctx.installing_update), Arc::clone(&ctx.state));
            ctx.state.bump_state_rev();
            ctx.updates
                .set(UpdateStatus::Installing(manifest.short_sha.clone()));
            bridge.notify_push_needed();

            let ctx = Arc::clone(ctx);
            let bridge = Arc::clone(bridge);

            thread::spawn(move || match updater::download_and_verify(&manifest) {
                Ok(staged) => match bridge.apply_staged_update(&ctx.state, &ctx.updates, staged) {
                    Ok(true) => {
                        drop(guard);
                        bridge.send_async_reply(
                            req_id,
                            UiActionResult::ok(Some("Update verified — relaunching…"), None),
                        );
                        std::process::exit(0);
                    }
                    Ok(false) => {
                        drop(guard);
                        bridge.notify_push_needed();
                        bridge.send_async_reply(
                            req_id,
                            UiActionResult::err("Update relaunch failed; restored live worker"),
                        );
                    }
                    Err(e) => {
                        ctx.updates.set(UpdateStatus::Failed);
                        drop(guard);
                        bridge.notify_push_needed();
                        bridge.send_async_reply(req_id, UiActionResult::err(e));
                    }
                },
                Err(e) => {
                    log::warn(&format!("Manual update download/verify failed: {e}"));
                    ctx.updates.set(UpdateStatus::Failed);
                    drop(guard);
                    bridge.notify_push_needed();
                    bridge.send_async_reply(
                        req_id,
                        UiActionResult::err(format!("Update download failed: {e}")),
                    );
                }
            });
            None
        }
        UiCommand::RecycleHotPool => {
            let ctx = Arc::clone(ctx);
            let bridge = Arc::clone(bridge);
            thread::spawn(move || {
                let res = match WorkerState::recycle_hot_pool(&ctx.state) {
                    Ok(()) => UiActionResult::ok(Some("Hot Python pool recycled"), None),
                    Err(e) => UiActionResult::err(e),
                };
                bridge.notify_push_needed();
                bridge.send_async_reply(req_id, res);
            });
            None
        }
        UiCommand::ClearLogView => {
            log::clear_memory_ring();
            ctx.pending_log_reset.store(true, Ordering::SeqCst);
            ctx.last_log_seq.store(0, Ordering::SeqCst);
            bridge.notify_push_needed();
            Some(UiActionResult::ok(Some("Log view cleared"), None))
        }
        UiCommand::OpenPath { kind } => {
            match kind {
                OpenPathKind::DataDir => bridge.open_path(&ctx.data_dir, true),
                OpenPathKind::LogFile => bridge.open_path(&ctx.log_path, false),
                OpenPathKind::ConfigFile => bridge.open_path(&ctx.config_path, false),
            }
            Some(UiActionResult::ok(None::<String>, None))
        }
        UiCommand::RestartWorker => {
            if ctx.shutting_down.swap(true, Ordering::SeqCst) {
                return Some(UiActionResult::err(
                    "Shutdown or restart already in progress",
                ));
            }
            log::info("Restart requested from dashboard; draining active renders…");
            bridge.request_restart(Arc::clone(&ctx.state));
            bridge.notify_push_needed();
            Some(UiActionResult::ok(Some("Draining active renders…"), None))
        }
        UiCommand::QuitWorker => {
            if ctx.shutting_down.swap(true, Ordering::SeqCst) {
                return Some(UiActionResult::err(
                    "Shutdown or restart already in progress",
                ));
            }
            log::info("Quit requested from dashboard; draining active renders…");
            bridge.request_quit(Arc::clone(&ctx.state));
            bridge.notify_push_needed();
            Some(UiActionResult::ok(Some("Draining active renders…"), None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use crate::ui::protocol::tests::test_context;

    struct MockBridge {
        startup: Mutex<bool>,
        startup_err: Mutex<Option<String>>,
        clipboard: Mutex<Vec<String>>,
        opened: Mutex<Vec<(PathBuf, bool)>>,
        paused_events: Mutex<Vec<bool>>,
        startup_events: Mutex<Vec<bool>>,
        push_count: Mutex<usize>,
        restart_count: Mutex<usize>,
        quit_count: Mutex<usize>,
        async_replies: Mutex<Vec<(u64, UiActionResult)>>,
    }

    impl MockBridge {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                startup: Mutex::new(false),
                startup_err: Mutex::new(None),
                clipboard: Mutex::new(Vec::new()),
                opened: Mutex::new(Vec::new()),
                paused_events: Mutex::new(Vec::new()),
                startup_events: Mutex::new(Vec::new()),
                push_count: Mutex::new(0),
                restart_count: Mutex::new(0),
                quit_count: Mutex::new(0),
                async_replies: Mutex::new(Vec::new()),
            })
        }
    }

    impl PlatformBridge for MockBridge {
        fn is_run_on_startup(&self) -> bool {
            *self.startup.lock().unwrap()
        }

        fn set_run_on_startup(&self, enabled: bool) -> Result<(), String> {
            if let Some(err) = self.startup_err.lock().unwrap().clone() {
                return Err(err);
            }
            *self.startup.lock().unwrap() = enabled;
            Ok(())
        }

        fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
            self.clipboard.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn open_path(&self, path: &Path, is_dir: bool) {
            self.opened
                .lock()
                .unwrap()
                .push((path.to_path_buf(), is_dir));
        }

        fn apply_staged_update(
            &self,
            _state: &Arc<WorkerState>,
            _updates: &Arc<UpdateState>,
            _staged: StagedUpdate,
        ) -> Result<bool, String> {
            Ok(false)
        }

        fn request_restart(&self, _state: Arc<WorkerState>) {
            *self.restart_count.lock().unwrap() += 1;
        }

        fn request_quit(&self, _state: Arc<WorkerState>) {
            *self.quit_count.lock().unwrap() += 1;
        }

        fn notify_paused_changed(&self, paused: bool) {
            self.paused_events.lock().unwrap().push(paused);
        }

        fn notify_startup_changed(&self, enabled: bool) {
            self.startup_events.lock().unwrap().push(enabled);
        }

        fn notify_push_needed(&self) {
            *self.push_count.lock().unwrap() += 1;
        }

        fn send_async_reply(&self, req_id: u64, result: UiActionResult) {
            self.async_replies.lock().unwrap().push((req_id, result));
        }
    }

    #[test]
    fn parses_every_ipc_command_variant_from_app_js_json() {
        let cases = [
            (r#"{"id":1,"cmd":"ready"}"#, UiCommand::Ready),
            (
                r#"{"id":2,"cmd":"set_paused","paused":true}"#,
                UiCommand::SetPaused { paused: true },
            ),
            (
                r#"{"id":3,"cmd":"set_run_on_startup","enabled":true}"#,
                UiCommand::SetRunOnStartup { enabled: true },
            ),
            (
                r#"{"id":4,"cmd":"copy_text","text":"abc","label":"Filtered logs"}"#,
                UiCommand::CopyText {
                    text: "abc".into(),
                    label: "Filtered logs".into(),
                },
            ),
            (r#"{"id":5,"cmd":"copy_vps_env"}"#, UiCommand::CopyVpsEnv),
            (r#"{"id":6,"cmd":"copy_endpoint"}"#, UiCommand::CopyEndpoint),
            (
                r#"{"id":7,"cmd":"save_config","config":{"host":"100.64.0.10","port":8765,"token":"0123456789abcdef","max_concurrent":2,"timeout_secs":60,"python_override":"","ffmpeg_override":"","auto_update":true,"start_minimized":false},"restart":false}"#,
                UiCommand::SaveConfig {
                    config: Config {
                        host: "100.64.0.10".into(),
                        port: 8765,
                        token: "0123456789abcdef".into(),
                        max_concurrent: 2,
                        timeout_secs: 60,
                        python_override: String::new(),
                        ffmpeg_override: String::new(),
                        auto_update: true,
                        start_minimized: false,
                    },
                    restart: false,
                },
            ),
            (
                r#"{"id":8,"cmd":"detect_tailscale_ip"}"#,
                UiCommand::DetectTailscaleIp,
            ),
            (
                r#"{"id":9,"cmd":"generate_token"}"#,
                UiCommand::GenerateToken,
            ),
            (
                r#"{"id":10,"cmd":"check_updates"}"#,
                UiCommand::CheckUpdates,
            ),
            (
                r#"{"id":11,"cmd":"install_update"}"#,
                UiCommand::InstallUpdate,
            ),
            (
                r#"{"id":12,"cmd":"recycle_hot_pool"}"#,
                UiCommand::RecycleHotPool,
            ),
            (
                r#"{"id":13,"cmd":"clear_log_view"}"#,
                UiCommand::ClearLogView,
            ),
            (
                r#"{"id":14,"cmd":"open_path","kind":"data_dir"}"#,
                UiCommand::OpenPath {
                    kind: OpenPathKind::DataDir,
                },
            ),
            (
                r#"{"id":15,"cmd":"open_path","kind":"log_file"}"#,
                UiCommand::OpenPath {
                    kind: OpenPathKind::LogFile,
                },
            ),
            (
                r#"{"id":16,"cmd":"open_path","kind":"config_file"}"#,
                UiCommand::OpenPath {
                    kind: OpenPathKind::ConfigFile,
                },
            ),
            (
                r#"{"id":17,"cmd":"restart_worker"}"#,
                UiCommand::RestartWorker,
            ),
            (r#"{"id":18,"cmd":"quit_worker"}"#, UiCommand::QuitWorker),
        ];

        for (idx, (raw, expected)) in cases.into_iter().enumerate() {
            let parsed = parse_ipc_request(raw).unwrap();
            assert_eq!(parsed.id, (idx + 1) as u64);
            assert_eq!(parsed.command, expected);
        }

        assert!(parse_ipc_request(r#"{"id":1,"cmd":"unknown_cmd"}"#).is_err());
    }

    #[test]
    fn ready_pause_startup_copy_open_and_generate_token_commands_work() {
        let ctx = test_context();
        let mock = MockBridge::new();
        let bridge: Arc<dyn PlatformBridge> = mock.clone();

        // Ready returns initial UiPushPayload with logs.reset = true.
        let res = execute_command(&ctx, &bridge, 1, UiCommand::Ready).unwrap();
        assert!(res.ok);
        let payload = res.payload.unwrap();
        assert_eq!(payload["snapshot"]["endpoint"], "http://100.64.0.10:8765");
        assert_eq!(payload["logs"]["reset"], true);

        // SetPaused toggles state.paused and notifies bridge.
        let res = execute_command(&ctx, &bridge, 2, UiCommand::SetPaused { paused: true }).unwrap();
        assert!(res.ok);
        assert!(ctx.state.paused.load(Ordering::Relaxed));
        assert_eq!(*mock.paused_events.lock().unwrap(), vec![true]);

        // SetRunOnStartup calls bridge (and propagates error when bridge fails).
        let res = execute_command(
            &ctx,
            &bridge,
            3,
            UiCommand::SetRunOnStartup { enabled: true },
        )
        .unwrap();
        assert!(res.ok);
        assert!(mock.is_run_on_startup());
        assert_eq!(*mock.startup_events.lock().unwrap(), vec![true]);

        *mock.startup_err.lock().unwrap() = Some("registry denied".into());
        let err = execute_command(
            &ctx,
            &bridge,
            4,
            UiCommand::SetRunOnStartup { enabled: false },
        )
        .unwrap();
        assert!(!err.ok);
        assert_eq!(err.toast.as_deref(), Some("registry denied"));

        // GenerateToken produces valid 64-hex token without mutating saved_config.
        let before_token = ctx.saved_config.lock().unwrap().token.clone();
        let gen_res = execute_command(&ctx, &bridge, 5, UiCommand::GenerateToken).unwrap();
        assert!(gen_res.ok);
        let tok = gen_res.payload.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(tok.len(), 64);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(ctx.saved_config.lock().unwrap().token, before_token);

        // CopyVpsEnv, CopyEndpoint, CopyText, OpenPath.
        assert!(
            execute_command(&ctx, &bridge, 6, UiCommand::CopyVpsEnv)
                .unwrap()
                .ok
        );
        assert!(
            execute_command(&ctx, &bridge, 7, UiCommand::CopyEndpoint)
                .unwrap()
                .ok
        );
        assert!(
            execute_command(
                &ctx,
                &bridge,
                8,
                UiCommand::CopyText {
                    text: "hello".into(),
                    label: "Sample".into()
                }
            )
            .unwrap()
            .ok
        );
        assert_eq!(mock.clipboard.lock().unwrap().len(), 3);

        execute_command(
            &ctx,
            &bridge,
            9,
            UiCommand::OpenPath {
                kind: OpenPathKind::DataDir,
            },
        )
        .unwrap();
        execute_command(
            &ctx,
            &bridge,
            10,
            UiCommand::OpenPath {
                kind: OpenPathKind::LogFile,
            },
        )
        .unwrap();
        execute_command(
            &ctx,
            &bridge,
            11,
            UiCommand::OpenPath {
                kind: OpenPathKind::ConfigFile,
            },
        )
        .unwrap();
        assert_eq!(mock.opened.lock().unwrap().len(), 3);
        assert!(mock.opened.lock().unwrap()[0].1);
        assert!(!mock.opened.lock().unwrap()[1].1);
    }

    #[test]
    fn save_config_validates_saves_atomically_tracks_restart_required_and_updates_auto_update() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let base_cfg = Config {
            host: "100.64.0.10".into(),
            port: 8765,
            token: "0123456789abcdef0123456789abcdef".into(),
            max_concurrent: 2,
            timeout_secs: 60,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        };
        let state = WorkerState::new(base_cfg.clone());
        let ctx = Arc::new(UiContext::new(
            state,
            Arc::new(UpdateState::new()),
            tmp.path().to_path_buf(),
            config_path.clone(),
            tmp.path().join("worker.log"),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        ));
        let mock = MockBridge::new();
        let bridge: Arc<dyn PlatformBridge> = mock.clone();

        // Invalid config is rejected without writing config.toml.
        let mut invalid = base_cfg.clone();
        invalid.port = 0;
        let bad_res = execute_command(
            &ctx,
            &bridge,
            1,
            UiCommand::SaveConfig {
                config: invalid,
                restart: false,
            },
        )
        .unwrap();
        assert!(!bad_res.ok);
        assert!(!config_path.exists());

        // Live-only change updates state.auto_update immediately and reports restart_required = false.
        let mut live = base_cfg.clone();
        live.auto_update = true;
        live.start_minimized = true;
        let live_res = execute_command(
            &ctx,
            &bridge,
            2,
            UiCommand::SaveConfig {
                config: live,
                restart: false,
            },
        )
        .unwrap();
        assert!(live_res.ok);
        assert_eq!(live_res.payload.unwrap()["restart_required"], json!(false));
        assert!(ctx.state.is_auto_update());
        assert!(config_path.exists());

        // Structural change with whitespace in host trims fields and sets restart_required = true.
        let mut structural = base_cfg;
        structural.host = " 100.64.0.77 ".into();
        structural.port = 9000;
        let struct_res = execute_command(
            &ctx,
            &bridge,
            3,
            UiCommand::SaveConfig {
                config: structural,
                restart: false,
            },
        )
        .unwrap();
        assert!(struct_res.ok);
        assert_eq!(struct_res.payload.unwrap()["restart_required"], json!(true));
        assert_eq!(ctx.saved_config.lock().unwrap().host, "100.64.0.77");
        assert!(ctx.build_snapshot(false).config.restart_required);

        // SaveConfig with restart: true triggers bridge.request_restart once.
        let restart_cfg = ctx.saved_config.lock().unwrap().clone();
        let rst_res = execute_command(
            &ctx,
            &bridge,
            4,
            UiCommand::SaveConfig {
                config: restart_cfg,
                restart: true,
            },
        )
        .unwrap();
        assert!(rst_res.ok);
        assert_eq!(*mock.restart_count.lock().unwrap(), 1);
        assert!(ctx.shutting_down.load(Ordering::SeqCst));
    }

    #[test]
    fn clear_log_view_and_shutdown_guards_and_script_formatters_work() {
        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("worker.log");
        let original = "[2026-12-17 10:00:00] [INFO] persisted line\n";
        fs::write(&log_path, original).unwrap();

        let state = WorkerState::new(Config {
            host: "100.64.0.10".into(),
            port: 8765,
            token: "0123456789abcdef0123456789abcdef".into(),
            max_concurrent: 2,
            timeout_secs: 60,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        });
        let ctx = Arc::new(UiContext::new(
            state,
            Arc::new(UpdateState::new()),
            tmp.path().to_path_buf(),
            tmp.path().join("config.toml"),
            log_path.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        ));
        let mock = MockBridge::new();
        let bridge: Arc<dyn PlatformBridge> = mock.clone();

        log::info("in-memory log entry before clear");
        let clear_res = execute_command(&ctx, &bridge, 1, UiCommand::ClearLogView).unwrap();
        assert!(clear_res.ok);
        assert!(ctx.pending_log_reset.load(Ordering::SeqCst));
        assert_eq!(ctx.last_log_seq.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read_to_string(&log_path).unwrap(), original);

        let delta = ctx.take_log_delta();
        assert!(delta.reset);

        // Concurrent check/install rejection.
        ctx.checking_updates.store(true, Ordering::SeqCst);
        let check_busy = execute_command(&ctx, &bridge, 2, UiCommand::CheckUpdates).unwrap();
        assert!(!check_busy.ok);
        ctx.checking_updates.store(false, Ordering::SeqCst);

        let no_upd = execute_command(&ctx, &bridge, 3, UiCommand::InstallUpdate).unwrap();
        assert!(!no_upd.ok);

        // QuitWorker / RestartWorker mutually exclusive via shutting_down guard.
        let quit_res = execute_command(&ctx, &bridge, 4, UiCommand::QuitWorker).unwrap();
        assert!(quit_res.ok);
        assert_eq!(*mock.quit_count.lock().unwrap(), 1);
        let dup_restart = execute_command(&ctx, &bridge, 5, UiCommand::RestartWorker).unwrap();
        assert!(!dup_restart.ok);
        assert_eq!(*mock.restart_count.lock().unwrap(), 0);

        // Reply & Push JS script formatters.
        let reply_js = format_reply_script(42, &UiActionResult::ok(Some("Done"), None));
        assert!(reply_js.starts_with("window.__vivyReply(42, "));
        assert!(reply_js.ends_with(");"));

        let push_js = format_push_script(&ctx.build_initial_payload(false));
        assert!(push_js.starts_with("window.__vivyPush("));
        assert!(push_js.ends_with(");"));
    }
}
