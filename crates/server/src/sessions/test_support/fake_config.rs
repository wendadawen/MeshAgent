//! `FakeDriver` 测试驱动配置、脚本 hook 上下文与门控原语。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, ProviderKind};
use mesh_providers::{DriverEvent, ProviderError};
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

pub(super) fn turn_finished(
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
) -> DriverEvent {
    DriverEvent::TurnFinished {
        ok,
        interrupted,
        error,
        usage: None,
    }
}

pub(super) fn emit_slot(slot: &TxSlot, ev: DriverEvent) {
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
    pub uncertain_steer: bool,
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
    pub background_tasks: Arc<AtomicBool>,
    pub approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    pub open_gate: Option<Gate>,
    pub stop_gate: Option<Gate>,
    pub interrupt_gate: Option<Gate>,
    pub probe_gate: Option<ArmedGate>,
    pub turn_hook: Option<TurnHook>,
    pub steer_hook: Option<TurnHook>,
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
            uncertain_steer: false,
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
            background_tasks: Arc::default(),
            approvals: Arc::default(),
            open_gate: None,
            stop_gate: None,
            interrupt_gate: None,
            probe_gate: None,
            turn_hook: None,
            steer_hook: None,
        }
    }

    pub(crate) fn wrapping_mock() -> Self {
        Self {
            delegate_mock: true,
            ..Self::new(ProviderKind::Mock)
        }
    }
}
