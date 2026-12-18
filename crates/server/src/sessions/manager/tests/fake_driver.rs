//! 会话管理器测试共享假驱动：统一覆盖审批、提问、上下文窗口、打断门控与慢退出场景。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ModelInfo, PermissionMode, ProviderInfo, ProviderKind};
use mesh_providers::{
    DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec, TurnInput,
};
use tokio::sync::{Mutex, Notify, mpsc};

pub(super) type LaunchLog = Arc<Mutex<Vec<(ProviderKind, Option<String>)>>>;
pub(super) type Gate = (Arc<Notify>, Arc<Notify>);

pub(super) struct FakeDriver {
    pub kind: ProviderKind,
    pub opens: LaunchLog,
    pub auto_compacts: Option<LaunchLog>,
    pub log: Arc<Mutex<Vec<String>>>,
    pub interrupts: Arc<AtomicUsize>,
    pub approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    pub stop_gate: Option<Gate>,
    pub interrupt_gate: Option<Gate>,
    /// 拉起闸门：`open` 先通知已进入，再等待放行，用于卡住冷启动窗口。
    pub open_gate: Option<Gate>,
}

impl FakeDriver {
    pub(super) fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            opens: Arc::default(),
            auto_compacts: None,
            log: Arc::default(),
            interrupts: Arc::default(),
            approvals: Arc::default(),
            stop_gate: None,
            interrupt_gate: None,
            open_gate: None,
        }
    }
}

struct FakeSession {
    external_id: String,
    missing_resume: bool,
    tx: mpsc::UnboundedSender<DriverEvent>,
    log: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    stop_gate: Option<Gate>,
    interrupt_gate: Option<Gate>,
}

#[async_trait]
impl DriverSession for FakeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let text = input.text;
        self.log.lock().await.push(text.clone());
        let _ = self.tx.send(DriverEvent::ExternalId {
            external_id: self.external_id.clone(),
        });
        if text == "block" {
            let _ = self.tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                summary: "执行命令".into(),
                detail: None,
            });
            return Ok(());
        }
        if text == "hold" {
            let _ = self.tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-hold".into(),
                tool_name: "shell".into(),
                summary: "等待".into(),
                detail: None,
            });
            return Ok(());
        }
        if text == "ask" {
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-1".into(),
                items: vec![mesh_protocol::QuestionItem {
                    id: "q1".into(),
                    prompt: "请确认方案".into(),
                    options: Vec::new(),
                    multi_select: false,
                }],
                deferred: false,
            });
            return Ok(());
        }
        if text == "win" {
            let _ = self.tx.send(DriverEvent::ContextWindow { limit: 258_400 });
        }
        if text.contains("[FAIL]") {
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: false,
                interrupted: false,
                error: Some(mesh_protocol::ErrorCode::TurnFailed.into()),
                usage: None,
            });
            return Ok(());
        }
        let _ = self.tx.send(DriverEvent::TextDelta {
            text: format!("echo:{text}"),
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        self.approvals
            .lock()
            .await
            .push((approval_id.to_owned(), decision));
        if approval_id == "ap-hold" {
            let _ = self.tx.send(DriverEvent::ContextWindow { limit: 400_000 });
        }
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn respond_question(&self, _: &str, answer: &str) -> Result<(), ProviderError> {
        let _ = self.tx.send(DriverEvent::TextDelta {
            text: format!("answered:{answer}"),
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = &self.interrupt_gate {
            entered.notify_one();
            release.notified().await;
        }
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn set_model(
        &self,
        _model: &str,
        _effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
        _context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn set_permission(&self, _permission: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        let _ = self.tx.send(DriverEvent::ContextUpdated {
            used: 32,
            limit: None,
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        if self.missing_resume {
            let _ = self.tx.send(DriverEvent::SessionReset {
                reason: "测试原生线程已失效".into(),
            });
        }
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        if let Some((called, release)) = &self.stop_gate {
            called.notify_one();
            release.notified().await;
        }
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for FakeDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.kind,
            label: "Fake".into(),
            protocol: "Mock".into(),
            available: true,
            version: Some("0".into()),
            models: vec![ModelInfo {
                id: "fake-model".into(),
                label: "Fake".into(),
                efforts: vec!["medium".into()],
                default_effort: Some("medium".into()),
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            default_model: Some("fake-model".into()),
            native_steer: false,
            // 与真实驱动一致：Mock 支持原生压缩，其余假厂商模拟不支持的一侧。
            native_compact: self.kind == ProviderKind::Mock,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(self.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.opens
            .lock()
            .await
            .push((self.kind, spec.external_id.clone()));
        if let Some((entered, release)) = &self.open_gate {
            entered.notify_one();
            release.notified().await;
        }
        if let Some(compacts) = &self.auto_compacts {
            compacts.lock().await.push((self.kind, spec.auto_compact));
        }
        let missing_resume = spec.external_id.as_deref() == Some("missing-thread");
        let external_id = match spec.external_id {
            Some(id) if !missing_resume => id,
            _ if self.kind == ProviderKind::Mock => "ext-1".into(),
            _ => "ext-2".into(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let session = FakeSession {
            external_id,
            missing_resume,
            tx,
            log: Arc::clone(&self.log),
            interrupts: Arc::clone(&self.interrupts),
            approvals: Arc::clone(&self.approvals),
            stop_gate: self.stop_gate.clone(),
            interrupt_gate: self.interrupt_gate.clone(),
        };
        Ok((Box::new(session), rx))
    }
}
