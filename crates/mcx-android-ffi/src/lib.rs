//! Android JNI bridge (`libmcx_android_ffi.so`) for MCX Mobile's `Phone Local` mode.
//!
//! Shares 100% of `mcx_core::protocol` (`McxEvent`, `EventSinkBridge`, `PendingInteractions`)
//! with PC Remote (`mcx --serve`) so Android UI renders both modes through a single pipeline.
//!
//! Hard Constraint C4: ZERO `#[cfg(windows)]` and ZERO `mcx-tui`/`mcx-win` dependencies.

use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::jboolean;
use jni::{JNIEnv, JavaVM};
use mcx_core::approval::ApprovalMode;
use mcx_core::commands::AppState;
use mcx_core::config::{
    CliOverrides, ComputerMode, Config, DEFAULT_API_MODE, DEFAULT_BASE_URL,
    DEFAULT_CONTEXT_WINDOW, DEFAULT_IDLE_TIMEOUT_MS, DEFAULT_MAX_STEPS, DEFAULT_MODEL,
    DEFAULT_SHELL_OUTPUT_CHARS, DEFAULT_SHELL_TIMEOUT_MS,
};
use mcx_core::protocol::{
    build_session_summaries, ApprovalResponsePayload, AskUserResponsePayload, EventSinkBridge,
    McxEvent, PendingInteractions, ReplayMessageDto,
};
use mcx_core::tools::DefaultPosixPlatform;
use serde::Deserialize;
use serde_json::json;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::runtime::Runtime;
use tokio::sync::{watch, Mutex as AsyncMutex};

/// Partial configuration JSON accepted by `initEngine` and `updateConfig`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileConfigPatch {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub api_mode: Option<String>,
    pub approval_mode: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_window: Option<usize>,
    pub stream: Option<bool>,
}

#[derive(Debug, Clone)]
struct MobileStatusCache {
    session_id: String,
    model: String,
    cwd: String,
    approval: String,
    tokens: u64,
    context_window: usize,
}

impl MobileStatusCache {
    fn from_app(app: &AppState) -> Self {
        Self {
            session_id: app.session_meta.id.clone(),
            model: app.cfg.model.clone(),
            cwd: app.cwd.to_string_lossy().to_string(),
            approval: app.approval.mode().as_str().to_string(),
            tokens: app.est_tokens(),
            context_window: app.cfg.context_window,
        }
    }

    fn to_event(&self, busy: bool) -> McxEvent {
        McxEvent::Status {
            mode: "phone".into(),
            model: self.model.clone(),
            cwd: self.cwd.clone(),
            approval: self.approval.clone(),
            computer: "off".into(),
            busy,
            tokens: self.tokens,
            context_window: self.context_window,
        }
    }
}

/// Core embedded engine used by Android JNI (and directly unit-tested on Linux).
pub struct MobileEngine {
    rt: Runtime,
    home_dir: Option<PathBuf>,
    app: Arc<AsyncMutex<AppState>>,
    emit: Arc<dyn Fn(McxEvent) + Send + Sync>,
    pending: Arc<PendingInteractions>,
    busy: Arc<AtomicBool>,
    cancel_tx: watch::Sender<bool>,
    tool_cancel_tx: watch::Sender<u64>,
    steer_queue: Arc<Mutex<VecDeque<String>>>,
    status_cache: Arc<Mutex<MobileStatusCache>>,
}

impl MobileEngine {
    pub fn init(
        workspace_dir: PathBuf,
        config_json: &str,
        emit: Arc<dyn Fn(McxEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(&workspace_dir)
            .map_err(|e| format!("failed to create workspace dir: {}", e))?;

        let patch: MobileConfigPatch = if config_json.trim().is_empty() {
            MobileConfigPatch::default()
        } else {
            serde_json::from_str(config_json)
                .map_err(|e| format!("invalid configJson: {}", e))?
        };

        let home_dir = workspace_dir
            .parent()
            .map(|p| p.to_path_buf())
            .or_else(|| Some(workspace_dir.clone()));

        let mut cfg = build_mobile_config(&patch, &workspace_dir, home_dir.as_deref());
        // Phone Local mode always keeps desktop Computer Use disabled.
        cfg.computer_mode = ComputerMode::Off;

        let app = AppState::new(cfg, workspace_dir, None, home_dir.clone(), false);
        let initial_cache = MobileStatusCache::from_app(&app);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("failed to start tokio runtime: {}", e))?;

        let (cancel_tx, _) = watch::channel(false);
        let (tool_cancel_tx, _) = watch::channel(0u64);

        let engine = Self {
            rt,
            home_dir,
            app: Arc::new(AsyncMutex::new(app)),
            emit,
            pending: Arc::new(PendingInteractions::new()),
            busy: Arc::new(AtomicBool::new(false)),
            cancel_tx,
            tool_cancel_tx,
            steer_queue: Arc::new(Mutex::new(VecDeque::new())),
            status_cache: Arc::new(Mutex::new(initial_cache)),
        };

        engine.emit_status();
        Ok(engine)
    }

    pub fn status_event(&self) -> McxEvent {
        let cache = self
            .status_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        cache.to_event(self.busy.load(Ordering::SeqCst))
    }

    pub fn status_json(&self) -> String {
        serde_json::to_string(&self.status_event()).unwrap_or_else(|_| "{}".into())
    }

    fn emit_status(&self) {
        (self.emit)(self.status_event());
    }

    /// Submit a user turn or `/slash` command. If already busy, queues as mid-turn steering.
    pub fn send_turn(&self, raw_text: &str) -> Result<bool, String> {
        let text = raw_text.trim().to_string();
        if text.is_empty() {
            return Err("empty input".into());
        }

        if self.busy.swap(true, Ordering::SeqCst) {
            self.steer_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(text);
            return Ok(true); // steered
        }

        let _ = self.cancel_tx.send(false);
        self.emit_status();

        let app = Arc::clone(&self.app);
        let emit = Arc::clone(&self.emit);
        let pending = Arc::clone(&self.pending);
        let busy = Arc::clone(&self.busy);
        let cancel_tx = self.cancel_tx.clone();
        let tool_cancel_tx = self.tool_cancel_tx.clone();
        let steer_queue = Arc::clone(&self.steer_queue);
        let status_cache = Arc::clone(&self.status_cache);
        let rt_handle = self.rt.handle().clone();

        self.rt.spawn_blocking(move || {
            rt_handle.block_on(async move {
                let started = Instant::now();
                let mut cancel_rx = cancel_tx.subscribe();
                let mut tool_cancel_rx = tool_cancel_tx.subscribe();
                let mut sink = EventSinkBridge::new(
                    Arc::clone(&emit),
                    Arc::clone(&pending),
                    cancel_tx.subscribe(),
                    tool_cancel_tx.subscribe(),
                );
                let platform = DefaultPosixPlatform;
                let mut guard = app.lock().await;
                let _action = guard
                    .handle_input_line_with_controls(
                        &text,
                        &platform,
                        &mut sink,
                        Some(&mut cancel_rx),
                        Some(&mut tool_cancel_rx),
                        Some(steer_queue),
                    )
                    .await;
                let snap = MobileStatusCache::from_app(&guard);
                drop(guard);

                *status_cache.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
                let aborted = *cancel_tx.borrow();
                busy.store(false, Ordering::SeqCst);

                (emit)(McxEvent::TurnDone {
                    ok: !aborted,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    error: if aborted {
                        Some("Turn cancelled".into())
                    } else {
                        None
                    },
                });
                (emit)(snap.to_event(false));
            });
        });

        Ok(false)
    }

    pub fn respond_approval(&self, payload: ApprovalResponsePayload) -> bool {
        self.pending.resolve_approval(payload)
    }

    pub fn respond_ask_user(&self, payload: AskUserResponsePayload) -> bool {
        self.pending.resolve_ask_user(payload)
    }

    pub fn cancel(&self, scope: &str) -> bool {
        match scope.trim().to_ascii_lowercase().as_str() {
            "tool" => {
                let next = *self.tool_cancel_tx.borrow() + 1;
                let _ = self.tool_cancel_tx.send(next);
                true
            }
            "turn" => {
                let _ = self.cancel_tx.send(true);
                let next = *self.tool_cancel_tx.borrow() + 1;
                let _ = self.tool_cancel_tx.send(next);
                self.pending.cancel_all();
                true
            }
            _ => false,
        }
    }

    pub fn update_config(&self, config_json: &str) -> Result<String, String> {
        let patch: MobileConfigPatch = serde_json::from_str(config_json)
            .map_err(|e| format!("invalid configJson: {}", e))?;

        let snap = self.rt.block_on(async {
            let mut guard = self.app.lock().await;
            if let Some(url) = patch.base_url.filter(|s| !s.trim().is_empty()) {
                guard.cfg.base_url = url.trim().trim_end_matches('/').to_string();
            }
            if let Some(key) = patch.api_key {
                guard.cfg.api_key = key.trim().to_string();
                guard.cfg.has_explicit_key = !guard.cfg.api_key.is_empty();
            }
            if let Some(model) = patch.model.filter(|s| !s.trim().is_empty()) {
                guard.cfg.model = model.trim().to_string();
                guard.session_meta.model = guard.cfg.model.clone();
            }
            if let Some(api_mode) = patch.api_mode.filter(|s| !s.trim().is_empty()) {
                let m = api_mode.trim().to_ascii_lowercase();
                if m == "chat" || m == "responses" {
                    guard.cfg.api_mode = m;
                }
            }
            if let Some(effort) = patch.reasoning_effort {
                guard.cfg.reasoning_effort = effort.trim().to_string();
            }
            if let Some(ctx) = patch.context_window.filter(|&n| n >= 4096) {
                guard.cfg.context_window = ctx;
            }
            if let Some(stream) = patch.stream {
                guard.cfg.stream = stream;
            }
            if let Some(mode_str) = patch.approval_mode {
                if let Some(mode) = ApprovalMode::parse(&mode_str) {
                    guard.cfg.approval_mode = mode;
                    guard.approval.set_mode(mode);
                }
            }
            guard.cfg.computer_mode = ComputerMode::Off;
            MobileStatusCache::from_app(&guard)
        });

        *self.status_cache.lock().unwrap_or_else(|e| e.into_inner()) = snap;
        self.emit_status();
        Ok(self.status_json())
    }

    pub fn list_sessions_json(&self) -> String {
        let current_id = self
            .status_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .clone();
        let sessions = build_session_summaries(self.home_dir.as_deref(), &current_id);
        json!({"ok": true, "sessions": sessions}).to_string()
    }

    pub fn resume_session_json(&self, session_id: &str) -> Result<String, String> {
        if self.busy.load(Ordering::SeqCst) {
            return Err("cannot resume while a turn is running".into());
        }
        let dir = mcx_core::session::sessions_dir(self.home_dir.as_deref());
        let (snap, resolved_id, title, messages) = self.rt.block_on(async {
            let mut guard = self.app.lock().await;
            let rec = mcx_core::session::find_session_by_id_or_latest(
                session_id.trim(),
                &guard.cwd,
                &dir,
            )
            .ok_or_else(|| format!("session not found: {}", session_id))?;
            let title = if rec.title.is_empty() {
                rec.id.clone()
            } else {
                mcx_core::session::clean_session_title(&rec.title)
            };
            let resolved_id = rec.id.clone();
            guard.adopt_session(rec, false, false);
            guard.cfg.computer_mode = ComputerMode::Off;
            let messages: Vec<ReplayMessageDto> = guard
                .replayable()
                .into_iter()
                .map(|(role, text)| ReplayMessageDto { role, text })
                .collect();
            let snap = MobileStatusCache::from_app(&guard);
            Ok::<_, String>((snap, resolved_id, title, messages))
        })?;
        *self.status_cache.lock().unwrap_or_else(|e| e.into_inner()) = snap;
        self.emit_status();
        Ok(json!({
            "ok": true,
            "session_id": resolved_id,
            "title": title,
            "messages": messages,
        })
        .to_string())
    }
}

fn build_mobile_config(
    patch: &MobileConfigPatch,
    workspace_dir: &std::path::Path,
    home_dir: Option<&std::path::Path>,
) -> Config {
    let overrides = CliOverrides {
        base_url: patch.base_url.clone().filter(|s| !s.trim().is_empty()),
        api_key: patch.api_key.clone().filter(|s| !s.trim().is_empty()),
        model: patch.model.clone().filter(|s| !s.trim().is_empty()),
        api_mode: patch.api_mode.clone().filter(|s| !s.trim().is_empty()),
        effort: patch.reasoning_effort.clone(),
        max_steps: None,
        context_window: patch.context_window,
        no_stream: matches!(patch.stream, Some(false)),
        yolo: patch
            .approval_mode
            .as_deref()
            .and_then(ApprovalMode::parse)
            == Some(ApprovalMode::Yolo),
        approval_mode: patch.approval_mode.clone(),
        computer_mode: Some("off".into()),
    };
    let mut cfg = mcx_core::config::load_config(&overrides, workspace_dir, None, home_dir);
    if cfg.base_url.trim().is_empty() {
        cfg.base_url = DEFAULT_BASE_URL.to_string();
    }
    if cfg.model.trim().is_empty() {
        cfg.model = DEFAULT_MODEL.to_string();
    }
    if cfg.api_mode.trim().is_empty() {
        cfg.api_mode = DEFAULT_API_MODE.to_string();
    }
    if cfg.context_window == 0 {
        cfg.context_window = DEFAULT_CONTEXT_WINDOW;
    }
    if cfg.shell_timeout_ms == 0 {
        cfg.shell_timeout_ms = DEFAULT_SHELL_TIMEOUT_MS;
    }
    if cfg.shell_output_chars == 0 {
        cfg.shell_output_chars = DEFAULT_SHELL_OUTPUT_CHARS;
    }
    if cfg.idle_timeout_ms == 0 {
        cfg.idle_timeout_ms = DEFAULT_IDLE_TIMEOUT_MS;
    }
    if cfg.max_steps == 0 {
        cfg.max_steps = DEFAULT_MAX_STEPS;
    }
    cfg.computer_mode = ComputerMode::Off;
    cfg
}

// ============================================================================
// Global Engine Slot + Android JNI Entrypoints (`com.mcx.mobile.engine.NativeBridge`)
// ============================================================================

static ENGINE: OnceLock<Mutex<Option<MobileEngine>>> = OnceLock::new();

fn engine_slot() -> &'static Mutex<Option<MobileEngine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

fn jstring_to_rust(env: &mut JNIEnv, s: JString) -> String {
    env.get_string(&s)
        .map(|js| js.into())
        .unwrap_or_default()
}

fn make_jni_emitter(jvm: JavaVM, callback_ref: GlobalRef) -> Arc<dyn Fn(McxEvent) + Send + Sync> {
    Arc::new(move |event: McxEvent| {
        let json_str = match serde_json::to_string(&event) {
            Ok(s) => s,
            Err(_) => return,
        };
        if let Ok(mut env) = jvm.attach_current_thread() {
            if let Ok(jstr) = env.new_string(&json_str) {
                let obj = callback_ref.as_obj();
                let _ = env.call_method(
                    obj,
                    "onEvent",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&JObject::from(jstr))],
                );
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeInit<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    workspace_dir: JString<'local>,
    config_json: JString<'local>,
    callback: JObject<'local>,
) -> JString<'local> {
    let ws = jstring_to_rust(&mut env, workspace_dir);
    let cfg = jstring_to_rust(&mut env, config_json);

    let res = (|| -> Result<String, String> {
        let jvm = env
            .get_java_vm()
            .map_err(|e| format!("get_java_vm failed: {}", e))?;
        let cb_ref = env
            .new_global_ref(callback)
            .map_err(|e| format!("new_global_ref failed: {}", e))?;
        let emitter = make_jni_emitter(jvm, cb_ref);
        let engine = MobileEngine::init(PathBuf::from(ws), &cfg, emitter)?;
        let status = engine.status_json();
        *engine_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(engine);
        Ok(status)
    })();

    let out = match res {
        Ok(status) => json!({"ok": true, "status": serde_json::from_str::<serde_json::Value>(&status).unwrap_or_default()}).to_string(),
        Err(e) => json!({"ok": false, "error": e}).to_string(),
    };
    env.new_string(out)
        .expect("couldn't create java string")
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeSendTurn<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    text: JString<'local>,
) -> JString<'local> {
    let input = jstring_to_rust(&mut env, text);
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let out = match guard.as_ref() {
        Some(engine) => match engine.send_turn(&input) {
            Ok(steered) => json!({"ok": true, "steered": steered}).to_string(),
            Err(e) => json!({"ok": false, "error": e}).to_string(),
        },
        None => json!({"ok": false, "error": "engine not initialized"}).to_string(),
    };
    env.new_string(out)
        .expect("couldn't create java string")
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeRespondApproval<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    id: JString<'local>,
    decision_json: JString<'local>,
) -> jboolean {
    let req_id = jstring_to_rust(&mut env, id);
    let raw = jstring_to_rust(&mut env, decision_json);
    let mut payload: ApprovalResponsePayload = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => ApprovalResponsePayload {
            id: req_id.clone(),
            decision: raw,
            reason: None,
        },
    };
    if payload.id.is_empty() {
        payload.id = req_id;
    }
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let ok = guard
        .as_ref()
        .map(|e| e.respond_approval(payload))
        .unwrap_or(false);
    jboolean::from(ok)
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeRespondAskUser<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    id: JString<'local>,
    answer_json: JString<'local>,
) -> jboolean {
    let req_id = jstring_to_rust(&mut env, id);
    let raw = jstring_to_rust(&mut env, answer_json);
    let mut payload: AskUserResponsePayload = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return jboolean::from(false),
    };
    if payload.id.is_empty() {
        payload.id = req_id;
    }
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let ok = guard
        .as_ref()
        .map(|e| e.respond_ask_user(payload))
        .unwrap_or(false);
    jboolean::from(ok)
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeCancel<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    scope: JString<'local>,
) -> jboolean {
    let sc = jstring_to_rust(&mut env, scope);
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let ok = guard.as_ref().map(|e| e.cancel(&sc)).unwrap_or(false);
    jboolean::from(ok)
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeUpdateConfig<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    config_json: JString<'local>,
) -> JString<'local> {
    let raw = jstring_to_rust(&mut env, config_json);
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let out = match guard.as_ref() {
        Some(engine) => match engine.update_config(&raw) {
            Ok(status) => json!({"ok": true, "status": serde_json::from_str::<serde_json::Value>(&status).unwrap_or_default()}).to_string(),
            Err(e) => json!({"ok": false, "error": e}).to_string(),
        },
        None => json!({"ok": false, "error": "engine not initialized"}).to_string(),
    };
    env.new_string(out)
        .expect("couldn't create java string")
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeListSessionsJson<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let out = match guard.as_ref() {
        Some(engine) => engine.list_sessions_json(),
        None => json!({"ok": false, "error": "engine not initialized"}).to_string(),
    };
    env.new_string(out)
        .expect("couldn't create java string")
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeResumeSessionJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    session_id: JString<'local>,
) -> JString<'local> {
    let sid = jstring_to_rust(&mut env, session_id);
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let out = match guard.as_ref() {
        Some(engine) => match engine.resume_session_json(&sid) {
            Ok(v) => v,
            Err(e) => json!({"ok": false, "error": e}).to_string(),
        },
        None => json!({"ok": false, "error": "engine not initialized"}).to_string(),
    };
    env.new_string(out)
        .expect("couldn't create java string")
}

#[no_mangle]
pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_nativeGetStatusJson<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    let guard = engine_slot().lock().unwrap_or_else(|e| e.into_inner());
    let out = guard
        .as_ref()
        .map(|e| e.status_json())
        .unwrap_or_else(|| "{}".into());
    env.new_string(out)
        .expect("couldn't create java string")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn mobile_engine_init_config_update_and_slash_turn() {
        let tmp = std::env::temp_dir().join(format!(
            "mcx_mobile_ffi_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let events = Arc::new(Mutex::new(Vec::<McxEvent>::new()));
        let ev_c = Arc::clone(&events);

        let engine = MobileEngine::init(
            tmp.clone(),
            r#"{"baseUrl":"https://api.example.com/v1","apiKey":"sk-test","model":"deepseek-chat","approvalMode":"ask"}"#,
            Arc::new(move |ev| {
                ev_c.lock().unwrap().push(ev);
            }),
        )
        .expect("init mobile engine");

        let st: serde_json::Value = serde_json::from_str(&engine.status_json()).unwrap();
        assert_eq!(st["type"], "status");
        assert_eq!(st["mode"], "phone");
        assert_eq!(st["model"], "deepseek-chat");
        assert_eq!(st["approval"], "ask");
        assert_eq!(st["computer"], "off");

        // Update config dynamically
        let updated = engine
            .update_config(r#"{"model":"qwen-coder","approvalMode":"yolo"}"#)
            .expect("update config");
        let st2: serde_json::Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(st2["model"], "qwen-coder");
        assert_eq!(st2["approval"], "yolo");

        // Send a local slash command `/status` and wait for TurnDone
        let steered = engine.send_turn("/status").expect("send /status");
        assert!(!steered);

        let mut got_done = false;
        for _ in 0..60 {
            if events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, McxEvent::TurnDone { ok: true, .. }))
            {
                got_done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(got_done, "expected TurnDone from /status");
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, McxEvent::Notice { .. })),
            "expected Notice output from /status"
        );

        assert!(engine.cancel("tool"));
        assert!(engine.cancel("turn"));
        assert!(!engine.cancel("invalid"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mobile_engine_list_and_resume_session() {
        let base = std::env::temp_dir().join(format!(
            "mcx_ffi_resume_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws_dir = base.join("workspace");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let events: Arc<Mutex<Vec<McxEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_clone = Arc::clone(&events);
        let engine = MobileEngine::init(
            ws_dir.clone(),
            r#"{"model":"deepseek-chat","approvalMode":"ask"}"#,
            Arc::new(move |ev| {
                ev_clone.lock().unwrap().push(ev);
            }),
        )
        .expect("init engine");

        // Save a synthetic session into the engine's home_dir sessions directory
        let sess_dir = mcx_core::session::sessions_dir(Some(&base));
        let meta = mcx_core::session::SessionMeta {
            id: "sess-v3-test-001".into(),
            created_at: mcx_core::session::now_millis(),
            cwd: ws_dir.to_string_lossy().to_string(),
            model: "deepseek-chat".into(),
        };
        let msgs = vec![
            mcx_gw::Message::user("帮我检查一下 Cargo.toml"),
            mcx_gw::Message::assistant("已检查完毕，依赖正常。", Vec::new(), None),
        ];
        mcx_core::session::save_session(&meta, &msgs, &sess_dir);

        let listed: serde_json::Value =
            serde_json::from_str(&engine.list_sessions_json()).expect("parse list");
        assert_eq!(listed["ok"], true);
        let arr = listed["sessions"].as_array().expect("sessions array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "sess-v3-test-001");

        let resumed: serde_json::Value = serde_json::from_str(
            &engine
                .resume_session_json("sess-v3-test-001")
                .expect("resume"),
        )
        .expect("parse resume");
        assert_eq!(resumed["ok"], true);
        assert_eq!(resumed["session_id"], "sess-v3-test-001");
        let replay = resumed["messages"].as_array().expect("messages array");
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0]["role"], "user");
        assert_eq!(replay[1]["role"], "assistant");

        let _ = std::fs::remove_dir_all(&base);
    }
}
