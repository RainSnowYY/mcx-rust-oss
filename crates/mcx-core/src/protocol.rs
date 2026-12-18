//! Unified JSON event protocol and blocking-safe `UiSink` bridge shared by
//! PC Remote (`mcx --serve`) and Phone Local (`mcx-android-ffi`).
//!
//! Keeping a single canonical protocol in `mcx-core` guarantees zero drift
//! between both Android transport modes without adding any crate dependencies.

use crate::agent::{AskUserAnswer, AskUserOption, UiSink};
use crate::approval::{ApprovalDecision, ApprovalRequest, RiskLevel};
use crate::lock_unpoison;
use crate::tools::PlanStep;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Serializable plan step matching `McxEvent::Plan`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStepDto {
    pub step: String,
    pub status: String,
}

/// Serializable `ask_user` option matching `McxEvent::AskUserRequest`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskUserOptionDto {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSummaryDto {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub model: String,
    pub turn_count: usize,
    pub updated_at: u64,
    pub relative_time: String,
    pub current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplayMessageDto {
    pub role: String,
    pub text: String,
}

/// Build up to 30 saved session summaries sorted newest-first for mobile/remote clients.
pub fn build_session_summaries(
    home_dir: Option<&std::path::Path>,
    current_session_id: &str,
) -> Vec<SessionSummaryDto> {
    let dir = crate::session::sessions_dir(home_dir);
    crate::session::list_saved_sessions(&dir)
        .into_iter()
        .take(30)
        .map(|s| {
            let title = if s.title.is_empty() {
                s.id.clone()
            } else {
                crate::session::clean_session_title(&s.title)
            };
            let ts = s.updated_at.max(s.created_at);
            SessionSummaryDto {
                current: s.id == current_session_id,
                id: s.id,
                title,
                cwd: s.cwd,
                model: s.model,
                turn_count: s.turn_count,
                updated_at: ts,
                relative_time: crate::session::format_relative_time(ts),
            }
        })
        .collect()
}

/// Canonical event stream emitted by both `Phone Local` (JNI) and `PC Remote` (SSE).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McxEvent {
    Status {
        mode: String,
        model: String,
        cwd: String,
        approval: String,
        #[serde(default)]
        computer: String,
        busy: bool,
        tokens: u64,
        context_window: usize,
    },
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    TextDone,
    ToolStart {
        label: String,
    },
    ToolResult {
        label: String,
        ok: bool,
        summary: String,
    },
    Diff {
        rel_path: String,
        removed: Vec<String>,
        added: Vec<String>,
    },
    Plan {
        explanation: String,
        steps: Vec<PlanStepDto>,
    },
    ApprovalRequest {
        id: String,
        tool: String,
        risk: String,
        #[serde(default)]
        target: String,
        summary: String,
    },
    AskUserRequest {
        id: String,
        question: String,
        options: Vec<AskUserOptionDto>,
    },
    Notice {
        text: String,
    },
    TurnDone {
        ok: bool,
        elapsed_ms: u64,
        error: Option<String>,
    },
    Heartbeat,
}

/// Client response payload for `POST /api/v1/approval` and `respondApproval`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalResponsePayload {
    pub id: String,
    pub decision: String,
    #[serde(default)]
    pub reason: Option<String>,
}

impl ApprovalResponsePayload {
    pub fn into_decision(self) -> ApprovalDecision {
        match self.decision.trim().to_ascii_lowercase().as_str() {
            "allow_once" | "once" | "allow" => ApprovalDecision::AllowOnce,
            "allow_session" | "session" => ApprovalDecision::AllowSession,
            "allow_and_yolo" | "yolo" => ApprovalDecision::AllowAndYolo,
            _ => ApprovalDecision::Deny(self.reason),
        }
    }
}

/// Client response payload for `POST /api/v1/ask_user` and `respondAskUser`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskUserResponsePayload {
    pub id: String,
    #[serde(default)]
    pub selected: Option<usize>,
    #[serde(default)]
    pub custom_text: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
}

/// Client cancel payload for `POST /api/v1/cancel` and `cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelPayload {
    pub scope: String,
}

struct PendingApproval {
    event: McxEvent,
    tx: mpsc::Sender<ApprovalDecision>,
}

struct PendingAskUser {
    event: McxEvent,
    options: Vec<AskUserOption>,
    tx: mpsc::Sender<AskUserAnswer>,
}

/// Thread-safe registry of in-flight approval and `ask_user` prompts.
///
/// Also stores the active prompt `McxEvent` so SSE clients reconnecting mid-prompt
/// (e.g., over campus Wi-Fi / Tailscale) immediately receive the pending modal.
pub struct PendingInteractions {
    seq: AtomicU64,
    approvals: Mutex<HashMap<String, PendingApproval>>,
    ask_users: Mutex<HashMap<String, PendingAskUser>>,
}

impl Default for PendingInteractions {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingInteractions {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            approvals: Mutex::new(HashMap::new()),
            ask_users: Mutex::new(HashMap::new()),
        }
    }

    fn next_id(&self, prefix: &str) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{}-{}", prefix, n)
    }

    pub fn register_approval(
        &self,
        req: &ApprovalRequest,
    ) -> (String, McxEvent, mpsc::Receiver<ApprovalDecision>) {
        let id = self.next_id("apr");
        let risk = match req.risk {
            RiskLevel::WorkspaceWrite => "workspace_write",
            RiskLevel::ShellOrExternal => "shell_or_external",
            RiskLevel::HighRisk => "high_risk",
        }
        .to_string();
        let event = McxEvent::ApprovalRequest {
            id: id.clone(),
            tool: req.tool_name.clone(),
            risk,
            target: req.target.clone(),
            summary: req.summary.clone(),
        };
        let (tx, rx) = mpsc::channel();
        lock_unpoison(&self.approvals).insert(
            id.clone(),
            PendingApproval {
                event: event.clone(),
                tx,
            },
        );
        (id, event, rx)
    }

    pub fn remove_approval(&self, id: &str) {
        lock_unpoison(&self.approvals).remove(id);
    }

    pub fn resolve_approval(&self, payload: ApprovalResponsePayload) -> bool {
        let entry = lock_unpoison(&self.approvals).remove(&payload.id);
        if let Some(pending) = entry {
            let _ = pending.tx.send(payload.into_decision());
            true
        } else {
            false
        }
    }

    pub fn register_ask_user(
        &self,
        question: &str,
        options: &[AskUserOption],
    ) -> (String, McxEvent, mpsc::Receiver<AskUserAnswer>) {
        let id = self.next_id("ask");
        let event = McxEvent::AskUserRequest {
            id: id.clone(),
            question: question.to_string(),
            options: options
                .iter()
                .map(|o| AskUserOptionDto {
                    label: o.label.clone(),
                    description: o.description.clone(),
                })
                .collect(),
        };
        let (tx, rx) = mpsc::channel();
        lock_unpoison(&self.ask_users).insert(
            id.clone(),
            PendingAskUser {
                event: event.clone(),
                options: options.to_vec(),
                tx,
            },
        );
        (id, event, rx)
    }

    pub fn remove_ask_user(&self, id: &str) {
        lock_unpoison(&self.ask_users).remove(id);
    }

    pub fn resolve_ask_user(&self, payload: AskUserResponsePayload) -> bool {
        let entry = lock_unpoison(&self.ask_users).remove(&payload.id);
        let Some(pending) = entry else {
            return false;
        };
        let answer = if payload.cancelled {
            AskUserAnswer::Cancelled
        } else if let Some(custom) = payload
            .custom_text
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            AskUserAnswer::Custom(custom)
        } else if let Some(idx) = payload.selected {
            if let Some(opt) = pending.options.get(idx) {
                AskUserAnswer::Selected(opt.label.clone())
            } else {
                AskUserAnswer::Cancelled
            }
        } else {
            AskUserAnswer::Cancelled
        };
        let _ = pending.tx.send(answer);
        true
    }

    /// Snapshot of currently pending interactive prompt events for reconnecting clients.
    pub fn snapshot_events(&self) -> Vec<McxEvent> {
        let mut out = Vec::new();
        for p in lock_unpoison(&self.approvals).values() {
            out.push(p.event.clone());
        }
        for p in lock_unpoison(&self.ask_users).values() {
            out.push(p.event.clone());
        }
        out
    }

    /// Unblock all waiting interactive prompts (called on turn cancel or shutdown).
    pub fn cancel_all(&self) {
        let approvals: Vec<_> = lock_unpoison(&self.approvals).drain().collect();
        for (_, p) in approvals {
            let _ = p.tx.send(ApprovalDecision::Deny(Some("Cancelled".into())));
        }
        let asks: Vec<_> = lock_unpoison(&self.ask_users).drain().collect();
        for (_, p) in asks {
            let _ = p.tx.send(AskUserAnswer::Cancelled);
        }
    }
}

/// Default idle timeout for `ask_user` prompts (15 minutes, matching desktop TUI).
pub const DEFAULT_ASK_USER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// `UiSink` implementation that converts every core UI callback into `McxEvent`
/// and bridges synchronous approval / `ask_user` waits without deadlocking Tokio.
pub struct EventSinkBridge {
    emit: Arc<dyn Fn(McxEvent) + Send + Sync>,
    pending: Arc<PendingInteractions>,
    cancel_rx: watch::Receiver<bool>,
    tool_cancel_rx: watch::Receiver<u64>,
    ask_user_timeout: Duration,
}

impl EventSinkBridge {
    pub fn new(
        emit: Arc<dyn Fn(McxEvent) + Send + Sync>,
        pending: Arc<PendingInteractions>,
        cancel_rx: watch::Receiver<bool>,
        tool_cancel_rx: watch::Receiver<u64>,
    ) -> Self {
        Self {
            emit,
            pending,
            cancel_rx,
            tool_cancel_rx,
            ask_user_timeout: DEFAULT_ASK_USER_TIMEOUT,
        }
    }

    pub fn with_ask_user_timeout(mut self, timeout: Duration) -> Self {
        self.ask_user_timeout = timeout;
        self
    }

    fn send(&self, event: McxEvent) {
        (self.emit)(event);
    }

    fn wait_channel<T>(
        rx: &mpsc::Receiver<T>,
        cancel_rx: &watch::Receiver<bool>,
        tool_cancel_rx: &watch::Receiver<u64>,
        initial_tool_gen: u64,
        timeout: Option<Duration>,
    ) -> WaitOutcome<T> {
        let run_loop = || {
            let start = Instant::now();
            loop {
                if *cancel_rx.borrow() || *tool_cancel_rx.borrow() != initial_tool_gen {
                    return WaitOutcome::Cancelled;
                }
                if let Some(limit) = timeout {
                    if start.elapsed() >= limit {
                        return WaitOutcome::TimedOut;
                    }
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(v) => return WaitOutcome::Value(v),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return WaitOutcome::Cancelled,
                }
            }
        };

        run_loop()
    }
}

enum WaitOutcome<T> {
    Value(T),
    Cancelled,
    TimedOut,
}

impl UiSink for EventSinkBridge {
    fn on_text_delta(&mut self, text: &str) {
        if !text.is_empty() {
            self.send(McxEvent::TextDelta {
                text: text.to_string(),
            });
        }
    }

    fn on_reasoning_delta(&mut self, text: &str) {
        if !text.is_empty() {
            self.send(McxEvent::ReasoningDelta {
                text: text.to_string(),
            });
        }
    }

    fn on_text_done(&mut self) {
        self.send(McxEvent::TextDone);
    }

    fn on_tool_start(&mut self, label: &str) {
        self.send(McxEvent::ToolStart {
            label: label.to_string(),
        });
    }

    fn on_tool_result(&mut self, label: &str, ok: bool, summary: &str) {
        self.send(McxEvent::ToolResult {
            label: label.to_string(),
            ok,
            summary: summary.to_string(),
        });
    }

    fn on_diff(
        &mut self,
        rel_path: &str,
        removed: &[String],
        added: &[String],
        _show_path: bool,
    ) {
        self.send(McxEvent::Diff {
            rel_path: rel_path.to_string(),
            removed: removed.to_vec(),
            added: added.to_vec(),
        });
    }

    fn on_plan(&mut self, explanation: Option<&str>, plan: &[PlanStep]) {
        self.send(McxEvent::Plan {
            explanation: explanation.unwrap_or("").to_string(),
            steps: plan
                .iter()
                .map(|p| PlanStepDto {
                    step: p.step.clone(),
                    status: p.status.clone(),
                })
                .collect(),
        });
    }

    fn on_steer_injected(&mut self, text: &str) {
        self.send(McxEvent::Notice {
            text: format!("› [steer] {}", text),
        });
    }

    fn on_ask_user(&mut self, question: &str, options: &[AskUserOption]) -> AskUserAnswer {
        let initial_gen = *self.tool_cancel_rx.borrow();
        let (id, event, rx) = self.pending.register_ask_user(question, options);
        self.send(event);
        let outcome = Self::wait_channel(
            &rx,
            &self.cancel_rx,
            &self.tool_cancel_rx,
            initial_gen,
            Some(self.ask_user_timeout),
        );
        self.pending.remove_ask_user(&id);
        match outcome {
            WaitOutcome::Value(ans) => ans,
            WaitOutcome::Cancelled => AskUserAnswer::Cancelled,
            WaitOutcome::TimedOut => AskUserAnswer::TimedOut,
        }
    }

    fn request_approval(&mut self, req: &ApprovalRequest) -> ApprovalDecision {
        let initial_gen = *self.tool_cancel_rx.borrow();
        let (id, event, rx) = self.pending.register_approval(req);
        self.send(event);
        let outcome = Self::wait_channel(
            &rx,
            &self.cancel_rx,
            &self.tool_cancel_rx,
            initial_gen,
            None,
        );
        self.pending.remove_approval(&id);
        match outcome {
            WaitOutcome::Value(dec) => dec,
            WaitOutcome::Cancelled | WaitOutcome::TimedOut => {
                ApprovalDecision::Deny(Some("Cancelled".into()))
            }
        }
    }

    fn on_notice(&mut self, text: &str) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.send(McxEvent::Notice {
                text: trimmed.to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_json_tags_match_spec() {
        let status = serde_json::to_value(McxEvent::Status {
            mode: "remote".into(),
            model: "deepseek-chat".into(),
            cwd: "/work".into(),
            approval: "ask".into(),
            computer: "off".into(),
            busy: false,
            tokens: 1200,
            context_window: 128000,
        })
        .unwrap();
        assert_eq!(status["type"], "status");
        assert_eq!(status["mode"], "remote");
        assert_eq!(status["busy"], false);

        let hb = serde_json::to_value(McxEvent::Heartbeat).unwrap();
        assert_eq!(hb["type"], "heartbeat");

        let done = serde_json::to_value(McxEvent::TurnDone {
            ok: true,
            elapsed_ms: 420,
            error: None,
        })
        .unwrap();
        assert_eq!(done["type"], "turn_done");
        assert_eq!(done["elapsed_ms"], 420);
        assert!(done["error"].is_null());
    }

    #[test]
    fn approval_roundtrip_and_cancel_unblock() {
        let pending = Arc::new(PendingInteractions::new());
        let captured = Arc::new(Mutex::new(Vec::<McxEvent>::new()));
        let cap_clone = Arc::clone(&captured);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (_tool_tx, tool_rx) = watch::channel(0u64);

        let mut sink = EventSinkBridge::new(
            Arc::new(move |ev| lock_unpoison(&cap_clone).push(ev)),
            Arc::clone(&pending),
            cancel_rx,
            tool_rx,
        );

        let pending_bg = Arc::clone(&pending);
        let resolver = std::thread::spawn(move || {
            for _ in 0..40 {
                let snaps = pending_bg.snapshot_events();
                if let Some(McxEvent::ApprovalRequest { id, .. }) = snaps.first() {
                    assert!(pending_bg.resolve_approval(ApprovalResponsePayload {
                        id: id.clone(),
                        decision: "allow_session".into(),
                        reason: None,
                    }));
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("approval request never appeared");
        });

        let dec = sink.request_approval(&ApprovalRequest {
            tool_name: "write_file".into(),
            risk: RiskLevel::WorkspaceWrite,
            target: "a.txt".into(),
            summary: "write a.txt".into(),
        });
        resolver.join().unwrap();
        assert_eq!(dec, ApprovalDecision::AllowSession);

        // Now verify cancel unblocks ask_user immediately
        let cancel_bg = cancel_tx.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let _ = cancel_bg.send(true);
        });
        let ans = sink.on_ask_user(
            "Proceed?",
            &[AskUserOption {
                label: "Yes".into(),
                description: "Continue".into(),
            }],
        );
        canceller.join().unwrap();
        assert_eq!(ans, AskUserAnswer::Cancelled);
    }
}
