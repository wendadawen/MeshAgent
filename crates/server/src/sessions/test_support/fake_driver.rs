//! `sessions/` 与 `team/` 共享测试驱动替身：统一覆盖基础假驱动、脚本 hook、门控与 `MockDriver` 包装。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, ErrorCode, ErrorPayload, ModelInfo, PermissionMode, ProviderInfo,
    ProviderKind, QuestionItem,
};
use mesh_providers::{
    DriverEvent, DriverProcessStatus, DriverSession, MockDriver, ProviderError, SessionDriver,
    SessionLaunchSpec, TurnInput,
};
use tokio::sync::{Mutex, Notify, mpsc};

pub(crate) type LaunchLog = Arc<Mutex<Vec<(ProviderKind, Option<String>)>>>;
pub(crate) type Gate = (Arc<Notify>, Arc<Notify>);
pub(crate) type TxSlot = Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<DriverEvent>>>>;
pub(crate) type TurnHook =
    Arc<dyn Fn(&TurnContext<'_>) -> Result<bool, ProviderError> + Send + Sync>;

/// 可武装的一次性门控（用于测试中精确卡住 `probe` 等回调）。
#[derive(Clone)]
pub(crate) struct ArmedGate {
    pub armed: Arc<AtomicBool>,
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
}

impl ArmedGate {
    pub(crate) fn new() -> Self {
        Self {
            armed: Arc::new(AtomicBool::new(false)),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }
    }
}

fn turn_finished(ok: bool, interrupted: bool, error: Option<ErrorPayload>) -> DriverEvent {
    DriverEvent::TurnFinished {
        ok,
        interrupted,
        error,
        usage: None,
    }
}

fn emit_slot(slot: &TxSlot, ev: DriverEvent) {
    if let Ok(guard) = slot.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(ev);
    }
}

/// 传给自定义 `send_turn` 脚本 hook 的上下文。
pub(crate) struct TurnContext<'a> {
    pub text: &'a str,
    pub tx_slot: &'a TxSlot,
}

impl TurnContext<'_> {
    pub(crate) fn emit(&self, ev: DriverEvent) {
        emit_slot(self.tx_slot, ev);
    }

    pub(crate) fn close(&self) {
        if let Ok(mut guard) = self.tx_slot.lock() {
            let _ = guard.take();
        }
    }

    pub(crate) fn clone_tx(&self) -> Option<mpsc::UnboundedSender<DriverEvent>> {
        self.tx_slot.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn finish(&self, ok: bool) {
        self.emit(turn_finished(
            ok,
            false,
            (!ok).then(|| ErrorCode::TurnFailed.into()),
        ));
    }

    pub(crate) fn finish_err(&self, msg: &str) {
        self.emit(turn_finished(
            false,
            false,
            Some(ErrorPayload::new(ErrorCode::TurnFailed, msg)),
        ));
    }
}

/// `FakeDriver` 配置与共享观测句柄。
pub(crate) struct FakeDriverConfig {
    pub kind: ProviderKind,
    pub models: Vec<String>,
    pub default_effort: Option<String>,
    pub supports_image: bool,
    pub available: Arc<AtomicBool>,
    pub native_steer: bool,
    pub native_compact: bool,
    pub delegate_mock: bool,
    pub hang_on_interrupt: bool,
    pub emit_tool: bool,
    pub echo_last_line: bool,
    pub fail_open: Arc<AtomicBool>,
    pub fail_send: Arc<AtomicBool>,
    pub opens: LaunchLog,
    pub auto_compacts: Option<LaunchLog>,
    pub log: Arc<Mutex<Vec<String>>>,
    pub steered: Arc<Mutex<Vec<String>>>,
    pub interrupts: Arc<AtomicUsize>,
    pub approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    pub open_gate: Option<Gate>,
    pub stop_gate: Option<Gate>,
    pub interrupt_gate: Option<Gate>,
    pub probe_gate: Option<ArmedGate>,
    pub turn_hook: Option<TurnHook>,
}

impl FakeDriverConfig {
    pub(crate) fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            models: vec!["fake-model".into()],
            default_effort: Some("medium".into()),
            supports_image: true,
            available: Arc::new(AtomicBool::new(true)),
            native_steer: false,
            native_compact: kind == ProviderKind::Mock,
            delegate_mock: false,
            hang_on_interrupt: false,
            emit_tool: false,
            echo_last_line: false,
            fail_open: Arc::new(AtomicBool::new(false)),
            fail_send: Arc::new(AtomicBool::new(false)),
            opens: Arc::default(),
            auto_compacts: None,
            log: Arc::default(),
            steered: Arc::default(),
            interrupts: Arc::default(),
            approvals: Arc::default(),
            open_gate: None,
            stop_gate: None,
            interrupt_gate: None,
            probe_gate: None,
            turn_hook: None,
        }
    }

    pub(crate) fn wrapping_mock() -> Self {
        Self {
            delegate_mock: true,
            ..Self::new(ProviderKind::Mock)
        }
    }
}

pub(crate) struct FakeDriver {
    pub cfg: Arc<FakeDriverConfig>,
    mock: Option<MockDriver>,
}

impl FakeDriver {
    pub(crate) fn new(kind: ProviderKind) -> Self {
        Self::from_config(FakeDriverConfig::new(kind))
    }

    pub(crate) fn from_config(cfg: FakeDriverConfig) -> Self {
        let mock = cfg.delegate_mock.then(MockDriver::new);
        Self {
            cfg: Arc::new(cfg),
            mock,
        }
    }
}

struct FakeSession {
    cfg: Arc<FakeDriverConfig>,
    external_id: String,
    missing_resume: bool,
    tx_slot: TxSlot,
    inner: Option<Box<dyn DriverSession>>,
    fwd_handle: Option<tokio::task::JoinHandle<()>>,
}

impl FakeSession {
    fn emit(&self, ev: DriverEvent) {
        emit_slot(&self.tx_slot, ev);
    }
}

#[async_trait]
impl DriverSession for FakeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let text = input.text.clone();
        self.cfg.log.lock().await.push(text.clone());
        if self.cfg.fail_send.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("模拟启动失败".into()));
        }
        if let Some(hook) = &self.cfg.turn_hook {
            let ctx = TurnContext {
                text: &text,
                tx_slot: &self.tx_slot,
            };
            if hook(&ctx)? {
                return Ok(());
            }
        }
        if let Some(inner) = &self.inner {
            return inner.send_turn(input).await;
        }
        self.emit(DriverEvent::ExternalId {
            external_id: self.external_id.clone(),
        });
        if self.cfg.hang_on_interrupt {
            self.emit(DriverEvent::ApprovalRequested {
                approval_id: "ap-hang".into(),
                tool_name: "shell".into(),
                summary: "挂死等待".into(),
                detail: None,
            });
            self.emit(DriverEvent::QuestionRequested {
                question_id: "q-hang".into(),
                items: vec![QuestionItem {
                    id: "qi".into(),
                    prompt: "挂死提问".into(),
                    options: Vec::new(),
                    multi_select: false,
                }],
                deferred: false,
            });
            return Ok(());
        }
        match text.as_str() {
            "block" | "hold" => {
                let (approval_id, summary) = if text == "hold" {
                    ("ap-hold", "等待")
                } else {
                    ("ap-1", "执行命令")
                };
                self.emit(DriverEvent::ApprovalRequested {
                    approval_id: approval_id.into(),
                    tool_name: "shell".into(),
                    summary: summary.into(),
                    detail: None,
                });
                return Ok(());
            }
            "ask" => {
                self.emit(DriverEvent::QuestionRequested {
                    question_id: "q-1".into(),
                    items: vec![QuestionItem {
                        id: "q1".into(),
                        prompt: "请确认方案".into(),
                        options: Vec::new(),
                        multi_select: false,
                    }],
                    deferred: false,
                });
                return Ok(());
            }
            "win" => self.emit(DriverEvent::ContextWindow { limit: 258_400 }),
            _ => {}
        }
        if text.contains("[FAIL]") {
            self.emit(turn_finished(
                false,
                false,
                Some(ErrorCode::TurnFailed.into()),
            ));
            return Ok(());
        }
        if self.cfg.emit_tool {
            self.emit(DriverEvent::ToolStarted {
                call_id: "tc-1".into(),
                name: "edit_file".into(),
                input_summary: "src/main.rs".into(),
            });
            self.emit(DriverEvent::ToolFinished {
                call_id: "tc-1".into(),
                ok: true,
                output_summary: "TOOL-OK-MARKER".into(),
                input_summary: None,
            });
        }
        let body = if self.cfg.echo_last_line {
            let tail = text.lines().last().unwrap_or(&text);
            format!("{:?}:{tail}", self.cfg.kind)
        } else {
            format!("echo:{text}")
        };
        self.emit(DriverEvent::TextDelta { text: body });
        self.emit(turn_finished(true, false, None));
        Ok(())
    }

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner.steer(input).await;
        }
        if !self.cfg.native_steer {
            return Err(ProviderError::Unsupported("no steer".into()));
        }
        self.cfg.steered.lock().await.push(input.text.clone());
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner.respond_approval(approval_id, decision).await;
        }
        self.cfg
            .approvals
            .lock()
            .await
            .push((approval_id.to_owned(), decision));
        if approval_id == "ap-hold" {
            self.emit(DriverEvent::ContextWindow { limit: 400_000 });
        }
        self.emit(turn_finished(true, false, None));
        Ok(())
    }

    async fn respond_question(&self, id: &str, answer: &str) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner.respond_question(id, answer).await;
        }
        self.emit(DriverEvent::TextDelta {
            text: format!("answered:{answer}"),
        });
        self.emit(turn_finished(true, false, None));
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        self.cfg.interrupts.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = &self.cfg.interrupt_gate {
            entered.notify_one();
            release.notified().await;
        }
        if let Some(inner) = &self.inner {
            return inner.interrupt().await;
        }
        if !self.cfg.hang_on_interrupt {
            self.emit(turn_finished(false, true, None));
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner
                .set_model(model, effort, fast, thinking, context_tier)
                .await;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner.set_permission(permission).await;
        }
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner.compact().await;
        }
        self.emit(DriverEvent::ContextUpdated {
            used: 32,
            limit: None,
        });
        self.emit(turn_finished(true, false, None));
        Ok(())
    }

    async fn process_status(&self) -> DriverProcessStatus {
        if let Some(inner) = &self.inner {
            return inner.process_status().await;
        }
        DriverProcessStatus {
            alive: false,
            pid: None,
        }
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        if let Some(inner) = &self.inner {
            return inner.warm_up().await;
        }
        if self.missing_resume {
            self.emit(DriverEvent::SessionReset {
                reason: "测试原生线程已失效".into(),
            });
        }
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        if let Some((called, release)) = &self.cfg.stop_gate {
            called.notify_one();
            release.notified().await;
        }
        if let Some(inner) = &self.inner {
            if let Ok(mut guard) = self.tx_slot.lock() {
                let _ = guard.take();
            }
            if let Some(handle) = &self.fwd_handle {
                handle.abort();
            }
            return inner.stop().await;
        }
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for FakeDriver {
    fn kind(&self) -> ProviderKind {
        self.cfg.kind
    }

    async fn probe(&self) -> ProviderInfo {
        let avail = self.cfg.available.load(Ordering::SeqCst);
        if let Some(gate) = &self.cfg.probe_gate
            && gate.armed.swap(false, Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        if let Some(mock) = &self.mock {
            let mut info = mock.probe().await;
            if !avail {
                info.available = false;
                info.models.clear();
            }
            return info;
        }
        let efforts: Vec<String> = self.cfg.default_effort.clone().into_iter().collect();
        ProviderInfo {
            kind: self.cfg.kind,
            label: "Fake".into(),
            protocol: "Mock".into(),
            available: avail,
            version: Some("0".into()),
            models: self
                .cfg
                .models
                .iter()
                .map(|id| ModelInfo {
                    id: id.clone(),
                    label: id.clone(),
                    efforts: efforts.clone(),
                    default_effort: self.cfg.default_effort.clone(),
                    supports_fast: false,
                    supports_thinking: false,
                    default_thinking: false,
                    supports_image: self.cfg.supports_image,
                    context_tiers: Vec::new(),
                    default_context_tier: None,
                })
                .collect(),
            default_model: self.cfg.models.first().cloned(),
            native_steer: self.cfg.native_steer,
            native_compact: self.cfg.native_compact,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(self.cfg.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.cfg
            .opens
            .lock()
            .await
            .push((self.cfg.kind, spec.external_id.clone()));
        if let Some((entered, release)) = &self.cfg.open_gate {
            entered.notify_one();
            release.notified().await;
        }
        if let Some(compacts) = &self.cfg.auto_compacts {
            compacts
                .lock()
                .await
                .push((self.cfg.kind, spec.auto_compact.clone()));
        }
        if self.cfg.fail_open.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("模拟拉起驱动失败".into()));
        }
        let missing_resume = spec.external_id.as_deref() == Some("missing-thread");
        let external_id = match spec.external_id.clone() {
            Some(id) if !missing_resume => id,
            _ if self.cfg.kind == ProviderKind::Mock => "ext-1".into(),
            _ => "ext-2".into(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let tx_slot: TxSlot = Arc::new(std::sync::Mutex::new(Some(tx)));
        let (inner, fwd_handle) = if let Some(mock) = &self.mock {
            let (inner_sess, mut inner_rx) = mock.open(spec).await?;
            let slot = Arc::clone(&tx_slot);
            let handle = tokio::spawn(async move {
                while let Some(ev) = inner_rx.recv().await {
                    let sent = slot
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|s| s.send(ev).is_ok()))
                        .unwrap_or(false);
                    if !sent {
                        break;
                    }
                }
            });
            (Some(inner_sess), Some(handle))
        } else {
            (None, None)
        };
        Ok((
            Box::new(FakeSession {
                cfg: Arc::clone(&self.cfg),
                external_id,
                missing_resume,
                tx_slot,
                inner,
                fwd_handle,
            }),
            rx,
        ))
    }
}
