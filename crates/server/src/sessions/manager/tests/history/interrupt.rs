//! 保持轮次挂起的测试驱动，以及停止当前轮时的历史查阅撤销、并发许可边界与 turn_id 核对回归。

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

use super::*;

type DriverRes<T = ()> = std::result::Result<T, ProviderError>;

#[derive(Default)]
struct InterruptGate {
    entered: Notify,
    release: Notify,
    fail: AtomicBool,
}

/// 保持轮次运行且不立即因 interrupt 结束的测试驱动，可选在 interrupt 期间挂起以模拟慢 CLI。
struct HoldDriver(Option<Arc<InterruptGate>>);

struct HoldSession {
    tx: mpsc::UnboundedSender<DriverEvent>,
    gate: Option<Arc<InterruptGate>>,
}

#[async_trait]
impl DriverSession for HoldSession {
    async fn send_turn(&self, input: TurnInput) -> DriverRes {
        if input.text == "deferred" {
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-def".into(),
                prompt: "延后问题".into(),
                options: vec![],
                items: vec![],
                deferred: true,
            });
        } else if input.text == "approval" {
            let _ = self.tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                summary: "执行命令".into(),
                detail: None,
            });
        }
        Ok(())
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> DriverRes {
        Ok(())
    }

    async fn interrupt(&self) -> DriverRes {
        if let Some(gate) = &self.gate {
            gate.entered.notify_one();
            gate.release.notified().await;
            if gate.fail.load(Ordering::SeqCst) {
                return Err(ProviderError::Process("cli busy".into()));
            }
        }
        Ok(())
    }

    async fn set_model(
        &self,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: bool,
        _: Option<&str>,
    ) -> DriverRes {
        Ok(())
    }

    async fn set_permission(&self, _: PermissionMode) -> DriverRes {
        Ok(())
    }

    async fn compact(&self) -> DriverRes {
        Ok(())
    }

    async fn stop(&self) -> DriverRes {
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for HoldDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    async fn probe(&self) -> ProviderInfo {
        FakeDriver {
            kind: ProviderKind::Mock,
            opens: Arc::default(),
            log: Arc::default(),
            interrupts: Arc::default(),
            approvals: Arc::default(),
        }
        .probe()
        .await
    }

    async fn open(
        &self,
        _: SessionLaunchSpec,
    ) -> DriverRes<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((
            Box::new(HoldSession {
                tx,
                gate: self.0.clone(),
            }),
            rx,
        ))
    }
}

async fn pair_with(
    gate: Option<Arc<InterruptGate>>,
) -> Result<(Arc<SessionManager>, String, String)> {
    let dir = std::env::temp_dir().join(format!("mesh-hist-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(HoldDriver(gate)));
    let m = Arc::new(SessionManager::new(store.clone(), Arc::new(reg), dir));
    let me = create(&m, PermissionMode::Auto).await?;
    let source = create(&m, PermissionMode::Auto).await?;
    append_text(&store, &source, "来源正文").await?;
    Ok((m, me, source))
}

pub(super) async fn hold_pair() -> Result<(Arc<SessionManager>, String, String)> {
    pair_with(None).await
}

async fn gate_pair() -> Result<(Arc<SessionManager>, Arc<InterruptGate>, String, String)> {
    let gate = Arc::new(InterruptGate::default());
    let (m, me, source) = pair_with(Some(Arc::clone(&gate))).await?;
    Ok((m, gate, me, source))
}

#[tokio::test]
async fn interrupt_revokes_history_before_cli_returns_and_preserves_other_approval() -> Result {
    let (m, gate, me, source) = gate_pair().await?;
    let mut rx = m.subscribe();
    m.send_message(&me, "approval", vec![], false).await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::ApprovalRequested { request } if request.id == "ap-1"),
    )
    .await?;
    let (hist_id, reply) = request(&m, &me).await?;
    let entered = gate.entered.notified();
    let interrupt = tokio::spawn({
        let (m, me) = (Arc::clone(&m), me.clone());
        async move { m.interrupt_session(&me).await }
    });
    tokio::time::timeout(Duration::from_secs(3), entered).await?;

    // 等待 CLI 响应取消期间：历史查阅已立即解除阻塞，不留查阅卡，且不误关普通审批 ap-1。
    assert!(wait_reply(reply).await?.is_err());
    let detail = m.get_session_detail(&me, None, None).await?;
    assert_eq!(detail.pending_approvals.len(), 1);
    assert_eq!(detail.pending_approvals[0].id, "ap-1");
    assert_eq!(detail.session.status, SessionStatus::WaitingApproval);

    // 即使底层 interrupt 失败回滚 hold_queue，已撤销的历史查阅卡也绝不能被晚到许可放行。
    gate.fail.store(true, Ordering::SeqCst);
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), interrupt)
            .await??
            .is_err()
    );
    assert!(m.grant_history(&me, &hist_id, &source).await.is_err());
    Ok(())
}

#[tokio::test]
async fn interrupt_clears_sole_history_card_while_waiting_cli_and_blocks_late_grant() -> Result {
    let (m, gate, me, source) = gate_pair().await?;
    m.send_message(&me, "plain", vec![], false).await?;
    let (hist_id, reply) = request(&m, &me).await?;
    let mut rx = m.subscribe();
    let entered = gate.entered.notified();
    let interrupt = tokio::spawn({
        let (m, me) = (Arc::clone(&m), me.clone());
        async move { m.interrupt_session(&me).await }
    });
    tokio::time::timeout(Duration::from_secs(3), entered).await?;

    // 仅剩查阅卡时，等待 CLI 期间不再处于 WaitingApproval，并立即广播拒绝事件。
    assert!(wait_reply(reply).await?.is_err());
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::ApprovalResolved {
                approval_id,
                decision: ApprovalDecision::Deny,
                history_source_id: None,
                ..
            } if approval_id == &hist_id
        )
    })
    .await?;
    let detail = m.get_session_detail(&me, None, None).await?;
    assert!(detail.pending_approvals.is_empty());
    assert_eq!(detail.session.status, SessionStatus::Running);

    // 等待 CLI 期间并发到达的晚到许可不得越界放行。
    let late_grant = tokio::spawn({
        let (m, me, id, src) = (Arc::clone(&m), me.clone(), hist_id.clone(), source.clone());
        async move { m.grant_history(&me, &id, &src).await }
    });
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), interrupt).await???;
    assert!(
        tokio::time::timeout(Duration::from_secs(3), late_grant)
            .await??
            .is_err()
    );
    assert!(
        read(&m, &me, json!({"reason": "停止后再次申请"}))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn turn_id_mismatch_never_cancels_other_turn_or_allows_late_grant() -> Result {
    let (m, me, source) = hold_pair().await?;
    m.send_message(&me, "plain", vec![], false).await?;
    let (hist_id, reply) = request(&m, &me).await?;
    let live = m.live_for(&me).await?;

    // 不同 turn_id 调用撤销不得误关当前轮的查阅卡。
    {
        let _action = live.action.lock().await;
        crate::sessions::history::cancel_for_turn_locked(&m.engine, &live, Some("other-turn"))
            .await;
    }
    assert!(!reply.is_finished());
    assert_eq!(
        m.get_session_detail(&me, None, None)
            .await?
            .pending_approvals
            .len(),
        1
    );

    // 若会话已切到新 turn_id，旧轮次遗留卡片绝不能被晚到许可放行。
    live.inner.lock().await.turn_id = Some("next-turn".into());
    assert!(m.grant_history(&me, &hist_id, &source).await.is_err());
    assert!(wait_reply(reply).await?.is_err());
    assert!(
        m.get_session_detail(&me, None, None)
            .await?
            .pending_approvals
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn persist_failure_during_interrupt_still_interrupts_and_leaves_no_grant() -> Result {
    let (m, gate, me, source) = gate_pair().await?;
    m.send_message(&me, "plain", vec![], false).await?;
    let (hist_id, reply) = request(&m, &me).await?;
    let live = m.live_for(&me).await?;
    // 制造真实的 SQLite 编码落盘失败，验证打断不会被写盘失败阻断，且无授权残留。
    live.inner.lock().await.session.context_used = Some(u64::MAX);
    let entered = gate.entered.notified();
    let interrupt = tokio::spawn({
        let (m, me) = (Arc::clone(&m), me.clone());
        async move { m.interrupt_session(&me).await }
    });
    tokio::time::timeout(Duration::from_secs(3), entered).await?;

    assert!(wait_reply(reply).await?.is_err());
    let detail = m.get_session_detail(&me, None, None).await?;
    assert!(detail.pending_approvals.is_empty());
    assert_eq!(detail.session.status, SessionStatus::Running);

    live.inner.lock().await.session.context_used = None;
    gate.fail.store(true, Ordering::SeqCst);
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), interrupt)
            .await??
            .is_err()
    );
    assert!(m.grant_history(&me, &hist_id, &source).await.is_err());
    Ok(())
}
