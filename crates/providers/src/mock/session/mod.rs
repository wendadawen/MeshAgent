//! 模拟会话：在内存中按输入标记确定性推进事件流。

mod run;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ExternalMcpServer, PermissionMode, TurnUsage};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

use crate::traits::{DriverEvent, DriverProcessStatus, DriverSession, ProviderError, TurnInput};

const CONTEXT_LIMIT: u64 = 128_000;
const TURN_OVERHEAD: u64 = 64;
const SLOW_TURN_BOUND: Duration = Duration::from_secs(180);

enum Outcome {
    Done(Option<TurnUsage>),
    Interrupted,
    Closed,
}

#[derive(Clone)]
struct TurnCtrl {
    cancel: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl TurnCtrl {
    fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }
}

struct Shared {
    events: mpsc::UnboundedSender<DriverEvent>,
    external_id: String,
    model: Mutex<String>,
    permission: Mutex<PermissionMode>,
    mcp_servers: Vec<ExternalMcpServer>,
    used: Mutex<u64>,
    stopped: AtomicBool,
    turn: Mutex<Option<TurnCtrl>>,
    approval: Mutex<Option<(String, oneshot::Sender<ApprovalDecision>)>>,
    question: Mutex<Option<(String, oneshot::Sender<String>)>>,
}

pub(super) struct MockSession {
    shared: Arc<Shared>,
}

impl MockSession {
    pub(super) fn new(
        events: mpsc::UnboundedSender<DriverEvent>,
        external_id: String,
        model: String,
        permission: PermissionMode,
        mcp_servers: Vec<ExternalMcpServer>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                events,
                external_id,
                model: Mutex::new(model),
                permission: Mutex::new(permission),
                mcp_servers,
                used: Mutex::new(0),
                stopped: AtomicBool::new(false),
                turn: Mutex::new(None),
                approval: Mutex::new(None),
                question: Mutex::new(None),
            }),
        }
    }
}

#[async_trait]
impl DriverSession for MockSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        let ctrl = TurnCtrl::new();
        {
            let mut slot = self.shared.turn.lock().await;
            if slot.is_some() {
                return Err(ProviderError::Process("当前已有轮次在执行".into()));
            }
            *slot = Some(ctrl.clone());
        }
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            let outcome = run::perform(&shared, &ctrl, &input.text).await;
            clear_turn(&shared, &ctrl).await;
            *shared.approval.lock().await = None;
            *shared.question.lock().await = None;
            let event = match outcome {
                Outcome::Done(usage) => Some(DriverEvent::TurnFinished {
                    ok: true,
                    interrupted: false,
                    error: None,
                    usage,
                }),
                Outcome::Interrupted => Some(DriverEvent::TurnFinished {
                    ok: false,
                    interrupted: true,
                    error: None,
                    usage: None,
                }),
                Outcome::Closed => None,
            };
            if let Some(event) = event {
                let _ = shared.events.send(event);
            }
        });
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        let mut slot = self.shared.approval.lock().await;
        match slot.take() {
            Some((id, tx)) if id == approval_id => tx
                .send(decision)
                .map_err(|_| ProviderError::Process("审批请求已失效".into())),
            Some(other) => {
                *slot = Some(other);
                Err(ProviderError::InvalidInput("审批编号不匹配".into()))
            }
            None => Err(ProviderError::InvalidInput("当前没有待审批请求".into())),
        }
    }

    async fn respond_question(
        &self,
        question_id: &str,
        answer: &[mesh_protocol::QuestionAnswer],
    ) -> Result<(), ProviderError> {
        let answer = crate::question_summary(&run::question_items(), answer)?;
        let mut slot = self.shared.question.lock().await;
        match slot.take() {
            Some((id, tx)) if id == question_id => tx
                .send(answer)
                .map_err(|_| ProviderError::Process("提问请求已失效".into())),
            Some(other) => {
                *slot = Some(other);
                Err(ProviderError::InvalidInput("提问编号不匹配".into()))
            }
            None => Err(ProviderError::InvalidInput("当前没有待回答提问".into())),
        }
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if let Some(ctrl) = self.shared.turn.lock().await.as_ref().cloned() {
            ctrl.cancel.store(true, Ordering::SeqCst);
            ctrl.notify.notify_waiters();
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if let Some(tier) = context_tier.map(str::trim).filter(|s| !s.is_empty())
            && !matches!(tier.to_ascii_lowercase().as_str(), "200k" | "1m")
        {
            return Err(ProviderError::InvalidInput(format!(
                "未知的 Mock context_tier 参数值: {tier}"
            )));
        }
        if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty())
            && !matches!(eff.to_ascii_lowercase().as_str(), "low" | "medium" | "high")
        {
            return Err(ProviderError::InvalidInput(format!(
                "非法的 Mock effort 参数值: {eff}"
            )));
        }
        *self.shared.model.lock().await = model.to_string();
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        *self.shared.permission.lock().await = permission;
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if self.shared.turn.lock().await.is_some() {
            return Err(ProviderError::Process("当前已有轮次在执行".into()));
        }
        let used = {
            let mut used = self.shared.used.lock().await;
            *used /= 2;
            *used
        };
        self.shared
            .events
            .send(DriverEvent::ContextCompacted)
            .map_err(|_| ProviderError::Process("事件通道已关闭".into()))?;
        self.shared
            .events
            .send(DriverEvent::ContextUpdated {
                used,
                limit: Some(CONTEXT_LIMIT),
            })
            .map_err(|_| ProviderError::Process("事件通道已关闭".into()))?;
        self.shared
            .events
            .send(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            })
            .map_err(|_| ProviderError::Process("事件通道已关闭".into()))
    }

    async fn process_status(&self) -> DriverProcessStatus {
        DriverProcessStatus {
            alive: !self.shared.stopped.load(Ordering::SeqCst),
            pid: None,
        }
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        let _ = self
            .shared
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.interrupt().await
    }
}

async fn clear_turn(shared: &Shared, ctrl: &TurnCtrl) {
    let mut slot = shared.turn.lock().await;
    let same = match slot.as_ref() {
        Some(current) => Arc::ptr_eq(&current.notify, &ctrl.notify),
        None => false,
    };
    if same {
        *slot = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn v50_378_813_unique_call_ids_bracket_check_compact_limit_and_stopped_errors() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = MockSession::new(
            tx,
            "ext-1".into(),
            "mock-default".into(),
            PermissionMode::Auto,
            Vec::new(),
        );
        // 缺少右括号 "[need_approval" 不得误触发审批，且跨轮 call_id 不碰撞。
        session
            .send_turn(TurnInput::text("hello [need_approval"))
            .await
            .expect("turn1");
        let mut ids = Vec::new();
        for _ in 0..2 {
            while let Some(ev) = rx.recv().await {
                match ev {
                    DriverEvent::ApprovalRequested { .. } => panic!("不应误触发审批"),
                    DriverEvent::ToolStarted { call_id, .. } => ids.push(call_id),
                    DriverEvent::TurnFinished { .. } => break,
                    _ => {}
                }
            }
            if ids.len() == 1 {
                session
                    .send_turn(TurnInput::text("second"))
                    .await
                    .expect("turn2");
            }
        }
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);

        // compact() 返回明确 limit。
        session.compact().await.expect("compact");
        let mut saw_limit = false;
        while let Some(ev) = rx.recv().await {
            if let DriverEvent::ContextUpdated { limit, .. } = ev {
                saw_limit = limit == Some(CONTEXT_LIMIT);
            }
            if matches!(ev, DriverEvent::TurnFinished { .. }) {
                break;
            }
        }
        assert!(saw_limit);

        // stop() 后 set_model / set_permission 均返回 Err。
        session.stop().await.expect("stop");
        assert!(
            session
                .set_model("m2", None, false, false, None)
                .await
                .is_err()
        );
        assert!(session.set_permission(PermissionMode::Ask).await.is_err());
    }
}
