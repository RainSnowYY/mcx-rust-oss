//! Lightweight HTTP/1.1 + SSE remote control server (`mcx --serve`).
//!
//! Zero extra crate dependencies: built directly on `tokio::net::TcpListener`,
//! sharing `mcx_core::protocol` (`McxEvent`, `EventSinkBridge`, `PendingInteractions`)
//! with the Android embedded engine.

use mcx_core::commands::AppState;
use mcx_core::protocol::{
    build_session_summaries, ApprovalResponsePayload, AskUserResponsePayload, CancelPayload,
    EventSinkBridge, McxEvent, PendingInteractions, ReplayMessageDto,
};
use mcx_core::tools::PlatformHooks;
use mcx_win::HostPlatform;
use serde::Deserialize;
use serde_json::json;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
struct TurnRequest {
    text: String,
}

struct ServerState {
    token: String,
    home_dir: Option<std::path::PathBuf>,
    app: Arc<AsyncMutex<AppState>>,
    events_tx: broadcast::Sender<McxEvent>,
    pending: Arc<PendingInteractions>,
    busy: AtomicBool,
    cancel_tx: watch::Sender<bool>,
    tool_cancel_tx: watch::Sender<u64>,
    steer_queue: Arc<Mutex<VecDeque<String>>>,
    /// Cached latest status snapshot for lock-free `/health` & `/status` reads while a turn runs.
    status_cache: Mutex<StatusSnapshot>,
}

#[derive(Debug, Clone)]
struct StatusSnapshot {
    session_id: String,
    model: String,
    cwd: String,
    approval: String,
    computer: String,
    tokens: u64,
    context_window: usize,
}

impl StatusSnapshot {
    fn from_app(app: &AppState) -> Self {
        Self {
            session_id: app.session_meta.id.clone(),
            model: app.cfg.model.clone(),
            cwd: app.cwd.to_string_lossy().to_string(),
            approval: app.approval.mode().as_str().to_string(),
            computer: app.approval.computer_mode().as_str().to_string(),
            tokens: app.est_tokens(),
            context_window: app.cfg.context_window,
        }
    }

    fn to_event(&self, busy: bool) -> McxEvent {
        McxEvent::Status {
            mode: "remote".into(),
            model: self.model.clone(),
            cwd: self.cwd.clone(),
            approval: self.approval.clone(),
            computer: self.computer.clone(),
            busy,
            tokens: self.tokens,
            context_window: self.context_window,
        }
    }
}

impl ServerState {
    fn status_event(&self) -> McxEvent {
        let snap = self
            .status_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        snap.to_event(self.busy.load(Ordering::SeqCst))
    }

    fn update_status_from_app(&self, app: &AppState) {
        let snap = StatusSnapshot::from_app(app);
        *self.status_cache.lock().unwrap_or_else(|e| e.into_inner()) = snap;
    }

    fn broadcast_status(&self) {
        let _ = self.events_tx.send(self.status_event());
    }
}

/// Generate a 32-character lowercase hex Bearer token.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut bytes).is_ok() {
            filled = true;
        }
    }
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let pid = std::process::id() as u64;
        let stack_addr = (&bytes as *const [u8; 16]) as usize as u64;
        let mut s = nanos ^ (pid.wrapping_mul(0x517c_c1b7_2722_0a95)) ^ stack_addr;
        for chunk in bytes.chunks_mut(8) {
            s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes());
        }
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub async fn run_serve(
    app: AppState,
    bind_addr: &str,
    explicit_token: Option<String>,
) -> std::io::Result<()> {
    let token = explicit_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(generate_token);

    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr: SocketAddr = listener.local_addr()?;

    let initial_snap = StatusSnapshot::from_app(&app);
    let (events_tx, _) = broadcast::channel::<McxEvent>(512);
    let (cancel_tx, _) = watch::channel(false);
    let (tool_cancel_tx, _) = watch::channel(0u64);

    let home_dir = app.home_dir.clone();
    let state = Arc::new(ServerState {
        token: token.clone(),
        home_dir,
        app: Arc::new(AsyncMutex::new(app)),
        events_tx,
        pending: Arc::new(PendingInteractions::new()),
        busy: AtomicBool::new(false),
        cancel_tx,
        tool_cancel_tx,
        steer_queue: Arc::new(Mutex::new(VecDeque::new())),
        status_cache: Mutex::new(initial_snap.clone()),
    });

    println!("============================================================");
    println!("  MCX Remote Server (--serve) ready");
    println!("  Listen : http://{}", local_addr);
    println!("  CWD    : {}", initial_snap.cwd);
    println!("  Model  : {} (approval: {})", initial_snap.model, initial_snap.approval);
    println!("  Token  : {}", token);
    println!("  Pair   : mcx://remote?url=http://<TAILSCALE_IP>:{}&token={}", local_addr.port(), token);
    println!("============================================================");
    println!("Press Ctrl+C to stop.");

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                println!("\nShutting down MCX Remote Server...");
                let _ = state.cancel_tx.send(true);
                state.pending.cancel_all();
                let guard = state.app.lock().await;
                let platform = HostPlatform;
                guard.jobs.stop_all(&platform);
                platform.shutdown_warm_shell();
                break;
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _peer)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, st).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("accept error: {}", e);
                    }
                }
            }
        }
    }
    Ok(())
}

struct ParsedRequest {
    method: String,
    path: String,
    auth: Option<String>,
    filename: Option<String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Option<ParsedRequest>> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = header_str.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_uppercase();
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/").to_string();

    let mut content_length: usize = 0;
    let mut auth: Option<String> = None;
    let mut filename: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if key == "authorization" {
                auth = Some(val.to_string());
            } else if key == "x-filename" {
                filename = Some(val.to_string());
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "body too large",
        ));
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let to_read = (content_length - body.len()).min(8192);
        let mut chunk = vec![0u8; to_read];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    Ok(Some(ParsedRequest {
        method,
        path,
        auth,
        filename,
        body,
    }))
}

async fn write_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    value: &serde_json::Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-Filename\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nConnection: close\r\n\r\n",
        status,
        reason,
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}

async fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) -> std::io::Result<()> {
    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

    if req.method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-Filename\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).await?;
        return stream.flush().await;
    }

    // Verify Bearer token on all endpoints
    let authorized = req
        .auth
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(|tok| constant_time_eq(tok.trim().as_bytes(), state.token.as_bytes()))
        .unwrap_or(false);

    if !authorized {
        return write_json(
            &mut stream,
            401,
            "Unauthorized",
            &json!({"ok": false, "error": "invalid or missing Bearer token"}),
        )
        .await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/v1/health") => {
            let snap = state
                .status_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "version": mcx_core::VERSION_STRING,
                    "mode": "remote",
                    "model": snap.model,
                    "cwd": snap.cwd,
                    "approval": snap.approval,
                    "busy": state.busy.load(Ordering::SeqCst),
                }),
            )
            .await
        }

        ("GET", "/api/v1/status") => {
            let ev = state.status_event();
            let val = serde_json::to_value(ev).unwrap_or_else(|_| json!({}));
            write_json(&mut stream, 200, "OK", &val).await
        }

        ("GET", "/api/v1/events") => handle_sse(stream, state).await,

        ("POST", "/api/v1/turn") => {
            let parsed: TurnRequest = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid json: {}", e)}),
                    )
                    .await;
                }
            };
            let text = parsed.text.trim().to_string();
            if text.is_empty() {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "empty turn text"}),
                )
                .await;
            }

            if state.busy.swap(true, Ordering::SeqCst) {
                // Turn already running -> inject as mid-turn steering
                state
                    .steer_queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(text);
                return write_json(
                    &mut stream,
                    202,
                    "Accepted",
                    &json!({"ok": true, "steered": true}),
                )
                .await;
            }

            // Start a fresh turn in background
            let _ = state.cancel_tx.send(false);
            state.broadcast_status();

            let st = Arc::clone(&state);
            let rt_handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                rt_handle.block_on(async move {
                    let started = Instant::now();
                    let mut cancel_rx = st.cancel_tx.subscribe();
                    let mut tool_cancel_rx = st.tool_cancel_tx.subscribe();
                    let events_tx = st.events_tx.clone();
                    let mut sink = EventSinkBridge::new(
                        Arc::new(move |ev| {
                            let _ = events_tx.send(ev);
                        }),
                        Arc::clone(&st.pending),
                        st.cancel_tx.subscribe(),
                        st.tool_cancel_tx.subscribe(),
                    );
                    let platform = HostPlatform;
                    let mut app_guard = st.app.lock().await;
                    let _action = app_guard
                        .handle_input_line_with_controls(
                            &text,
                            &platform,
                            &mut sink,
                            Some(&mut cancel_rx),
                            Some(&mut tool_cancel_rx),
                            Some(Arc::clone(&st.steer_queue)),
                        )
                        .await;
                    st.update_status_from_app(&app_guard);
                    drop(app_guard);

                    let aborted = *st.cancel_tx.borrow();
                    st.busy.store(false, Ordering::SeqCst);
                    let _ = st.events_tx.send(McxEvent::TurnDone {
                        ok: !aborted,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        error: if aborted {
                            Some("Turn cancelled".into())
                        } else {
                            None
                        },
                    });
                    st.broadcast_status();
                });
            });

            write_json(
                &mut stream,
                202,
                "Accepted",
                &json!({"ok": true, "steered": false}),
            )
            .await
        }

        ("POST", "/api/v1/approval") => {
            let payload: ApprovalResponsePayload = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid json: {}", e)}),
                    )
                    .await;
                }
            };
            if state.pending.resolve_approval(payload) {
                write_json(&mut stream, 200, "OK", &json!({"ok": true})).await
            } else {
                write_json(
                    &mut stream,
                    404,
                    "Not Found",
                    &json!({"ok": false, "error": "approval id not pending"}),
                )
                .await
            }
        }

        ("POST", "/api/v1/ask_user") => {
            let payload: AskUserResponsePayload = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid json: {}", e)}),
                    )
                    .await;
                }
            };
            if state.pending.resolve_ask_user(payload) {
                write_json(&mut stream, 200, "OK", &json!({"ok": true})).await
            } else {
                write_json(
                    &mut stream,
                    404,
                    "Not Found",
                    &json!({"ok": false, "error": "ask_user id not pending"}),
                )
                .await
            }
        }

        ("POST", "/api/v1/cancel") => {
            let payload: CancelPayload = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid json: {}", e)}),
                    )
                    .await;
                }
            };
            let scope = payload.scope.trim().to_ascii_lowercase();
            match scope.as_str() {
                "tool" => {
                    let next = *state.tool_cancel_tx.borrow() + 1;
                    let _ = state.tool_cancel_tx.send(next);
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &json!({"ok": true, "scope": "tool"}),
                    )
                    .await
                }
                "turn" => {
                    let _ = state.cancel_tx.send(true);
                    let next = *state.tool_cancel_tx.borrow() + 1;
                    let _ = state.tool_cancel_tx.send(next);
                    state.pending.cancel_all();
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &json!({"ok": true, "scope": "turn"}),
                    )
                    .await
                }
                _ => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": "scope must be 'tool' or 'turn'"}),
                    )
                    .await
                }
            }
        }

        ("GET", "/api/v1/sessions") => {
            let current_id = state
                .status_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session_id
                .clone();
            let sessions = build_session_summaries(state.home_dir.as_deref(), &current_id);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "sessions": sessions}),
            )
            .await
        }

        ("POST", "/api/v1/sessions/resume") => {
            if state.busy.load(Ordering::SeqCst) {
                return write_json(
                    &mut stream,
                    409,
                    "Conflict",
                    &json!({"ok": false, "error": "cannot resume while a turn is running"}),
                )
                .await;
            }
            #[derive(Deserialize)]
            struct ResumeReq {
                id: String,
            }
            let parsed: ResumeReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid json: {}", e)}),
                    )
                    .await;
                }
            };
            let dir = mcx_core::session::sessions_dir(state.home_dir.as_deref());
            let mut app_guard = state.app.lock().await;
            let Some(rec) = mcx_core::session::find_session_by_id_or_latest(
                parsed.id.trim(),
                &app_guard.cwd,
                &dir,
            ) else {
                return write_json(
                    &mut stream,
                    404,
                    "Not Found",
                    &json!({"ok": false, "error": format!("session not found: {}", parsed.id)}),
                )
                .await;
            };
            let title = if rec.title.is_empty() {
                rec.id.clone()
            } else {
                mcx_core::session::clean_session_title(&rec.title)
            };
            let session_id = rec.id.clone();
            let platform = HostPlatform;
            app_guard.adopt_session(rec, false, platform.is_windows());
            let messages: Vec<ReplayMessageDto> = app_guard
                .replayable()
                .into_iter()
                .map(|(role, text)| ReplayMessageDto { role, text })
                .collect();
            state.update_status_from_app(&app_guard);
            drop(app_guard);
            state.broadcast_status();
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "session_id": session_id,
                    "title": title,
                    "messages": messages,
                }),
            )
            .await
        }

        ("POST", "/api/v1/upload") => {
            if req.body.is_empty() {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "empty file body"}),
                )
                .await;
            }
            let raw_name = req
                .filename
                .as_deref()
                .map(percent_decode_utf8)
                .unwrap_or_else(|| "upload.bin".to_string());
            let clean = sanitize_upload_filename(&raw_name);
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let final_name = format!("{}_{}", ts, clean);

            let cwd_str = state
                .status_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cwd
                .clone();
            let uploads_dir = std::path::PathBuf::from(&cwd_str).join(".mcx-uploads");
            if let Err(e) = std::fs::create_dir_all(&uploads_dir) {
                return write_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({"ok": false, "error": format!("mkdir failed: {}", e)}),
                )
                .await;
            }
            let dest = uploads_dir.join(&final_name);
            if let Err(e) = std::fs::write(&dest, &req.body) {
                return write_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({"ok": false, "error": format!("write failed: {}", e)}),
                )
                .await;
            }
            let rel_path = format!(".mcx-uploads/{}", final_name);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "rel_path": rel_path,
                    "size": req.body.len(),
                }),
            )
            .await
        }

        _ => {
            write_json(
                &mut stream,
                404,
                "Not Found",
                &json!({"ok": false, "error": "unknown endpoint"}),
            )
            .await
        }
    }
}

async fn write_sse_event(stream: &mut TcpStream, event: &McxEvent) -> std::io::Result<()> {
    let payload = serde_json::to_string(event).unwrap_or_else(|_| "{}".into());
    let frame = format!("data: {}\n\n", payload);
    stream.write_all(frame.as_bytes()).await?;
    stream.flush().await
}

async fn handle_sse(mut stream: TcpStream, state: Arc<ServerState>) -> std::io::Result<()> {
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
    stream.write_all(headers.as_bytes()).await?;
    stream.flush().await?;

    // Subscribe BEFORE sending snapshots so no event is missed between snapshot and stream.
    let mut rx = state.events_tx.subscribe();

    // Send initial status snapshot + any pending interactive prompts (campus/Tailscale reconnect safe)
    write_sse_event(&mut stream, &state.status_event()).await?;
    for pending_ev in state.pending.snapshot_events() {
        write_sse_event(&mut stream, &pending_ev).await?;
    }

    let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
    ticker.tick().await; // consume immediate first tick

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if write_sse_event(&mut stream, &McxEvent::Heartbeat).await.is_err() {
                    break;
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(ev) => {
                        if write_sse_event(&mut stream, &ev).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if write_sse_event(&mut stream, &state.status_event()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn sanitize_upload_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("upload.bin")
        .trim();
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_whitespace() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            cleaned.push('_');
        } else if !ch.is_control() {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim_matches('.').trim_matches('_');
    if trimmed.is_empty() {
        "upload.bin".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_token_is_32_hex_chars() {
        let t = generate_token();
        assert_eq!(t.len(), 32);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"secret123", b"secret123"));
        assert!(!constant_time_eq(b"secret123", b"secret124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }
}
