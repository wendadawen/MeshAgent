//! 会话管理器单元测试（续）：审批中断、上下文压缩、归档休眠与旧版历史边界。

use super::*;
use crate::workspace::LocalGitOps;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type EventRx = tokio::sync::broadcast::Receiver<EventEnvelope>;

pub(super) fn mock_params(
    cwd: Option<String>,
    title: Option<String>,
    permission: Option<PermissionMode>,
) -> CreateParams {
    CreateParams {
        provider: ProviderKind::Mock,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd,
        title,
        permission,
        roster: None,
    }
}

#[tokio::test]
async fn approval_and_interrupt_hold_queue() -> TestResult {
    let Harness {
        manager,
        log,
        interrupts,
        approvals,
        dir,
        ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let session = manager.create_session(mock_params(cwd, None, None)).await?;
    send_hold(&manager, &mut rx, &session.id, "block").await?;
    let (queued, queue_id) = manager
        .send_message(&session.id, "later", Vec::new(), false)
        .await?;
    assert!(queued);
    assert!(queue_id.is_some());
    manager.interrupt_session(&session.id).await?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    let detail = manager.get_session_detail(&session.id, None, None).await?;
    assert_eq!(detail.queue.len(), 1);
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert!(detail.pending_approvals.is_empty());
    assert_eq!(interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(log.lock().await.clone(), vec!["block".to_owned()]);
    manager
        .cancel_queued_message(&session.id, &detail.queue[0].id)
        .await?;

    send_hold(&manager, &mut rx, &session.id, "block").await?;
    let pending = manager.get_session_detail(&session.id, None, None).await?;
    assert_eq!(pending.session.status, SessionStatus::WaitingApproval);
    assert_eq!(pending.pending_approvals.len(), 1);
    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
        .await?;
    wait_ok(&mut rx).await?;
    let done = manager.get_session_detail(&session.id, None, None).await?;
    assert_eq!(done.session.status, SessionStatus::Idle);
    assert!(done.pending_approvals.is_empty());
    assert_eq!(
        approvals.lock().await.clone(),
        vec![("ap-1".into(), ApprovalDecision::Allow)]
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn compact_runs_lifecycle_and_rejects_busy() -> TestResult {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let session = manager.create_session(mock_params(cwd, None, None)).await?;
    manager.compact_session(&session.id).await?;
    wait_ok(&mut rx).await?;
    let detail = manager.get_session_detail(&session.id, None, None).await?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(detail.session.context_used, Some(32));

    send_hold(&manager, &mut rx, &session.id, "block").await?;
    assert!(manager.compact_session(&session.id).await.is_err());

    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn archive_and_idle_reap_release_idle_drivers_but_keep_busy() -> TestResult {
    let Harness {
        manager, dir, log, ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let idle_s = manager
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let busy_s = manager.create_session(mock_params(cwd, None, None)).await?;

    run_ok(&manager, &mut rx, &idle_s.id, "hello").await?;
    send_hold(&manager, &mut rx, &busy_s.id, "block").await?;

    assert_eq!(manager.reap_idle_drivers(Duration::ZERO).await, 1);
    assert!(manager.driver_of(&idle_s.id).await.is_none());
    assert!(manager.driver_of(&busy_s.id).await.is_some());

    run_ok(&manager, &mut rx, &idle_s.id, "again").await?;
    assert!(manager.driver_of(&idle_s.id).await.is_some());

    manager
        .archive_session(&idle_s.id, true, &LocalGitOps::new())
        .await?;
    assert!(manager.driver_of(&idle_s.id).await.is_none());
    assert_eq!(log.lock().await.as_slice(), ["hello", "block", "again"]);

    manager.shutdown_all().await;
    assert!(manager.driver_of(&busy_s.id).await.is_none());

    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn sleep_preserves_thread_and_history_and_rejects_busy() -> TestResult {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(None, None, None))
        .await?;
    run_ok(&manager, &mut rx, &session.id, "first").await?;
    let before = manager.get_session(&session.id).await?;
    assert!(before.external_id.is_some());
    let slept = manager.sleep_session(&session.id).await?;
    assert_eq!(slept.external_id, before.external_id);
    assert_eq!(slept.context_used, before.context_used);
    assert!(manager.driver_of(&session.id).await.is_none());
    let after = manager.get_session_detail(&session.id, None, None).await?;
    assert!(
        after
            .events
            .iter()
            .any(|env| matches!(&env.event, Event::UserMessage { text, .. } if text == "first"))
    );
    assert!(
        !after
            .events
            .iter()
            .any(|env| matches!(env.event, Event::SessionCleared))
    );
    send_hold(&manager, &mut rx, &session.id, "block").await?;
    assert!(manager.sleep_session(&session.id).await.is_err());
    assert!(manager.driver_of(&session.id).await.is_some());
    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn get_session_detail_paginates_on_turn_boundaries() -> TestResult {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let session = manager
        .create_session(mock_params(
            cwd,
            Some("分页测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await?;

    for prompt in ["第一轮", "第二轮", "第三轮"] {
        run_ok(&manager, &mut rx, &session.id, prompt).await?;
    }

    let full = manager
        .get_session_detail(&session.id, None, Some(200))
        .await?;
    assert!(!full.has_more);
    assert!(full.events.len() >= 9);

    let latest = manager
        .get_session_detail(&session.id, None, Some(5))
        .await?;
    assert!(latest.has_more);
    assert!(matches!(
        latest.events.first().map(|e| &e.event),
        Some(Event::UserMessage { .. } | Event::TurnStarted { .. })
    ));

    let mut collected = latest.events.clone();
    let mut cursor = latest.events.first().map(|e| e.seq);
    let mut has_more = latest.has_more;
    while has_more {
        let page = manager
            .get_session_detail(&session.id, cursor, Some(5))
            .await?;
        assert!(!page.events.is_empty());
        let mut next = page.events;
        next.extend(collected);
        collected = next;
        cursor = collected.first().map(|e| e.seq);
        has_more = page.has_more;
    }
    assert_eq!(
        collected.iter().map(|e| e.seq).collect::<Vec<_>>(),
        full.events.iter().map(|e| e.seq).collect::<Vec<_>>()
    );
    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn switch_agent_is_idempotent_and_preserves_handoff_across_failed_first_turn() -> TestResult {
    let Harness {
        manager, log, dir, ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let session = manager
        .create_session(mock_params(
            cwd,
            Some("切号回滚测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await?;

    run_ok(&manager, &mut rx, &session.id, "原始需求：请实现交接保护").await?;

    // 切到不同模型：写入一次 AgentSwitched，重复切换幂等短路
    let switch = || crate::sessions::SwitchAgentParams {
        session_id: session.id.clone(),
        provider: ProviderKind::Mock,
        model: Some("mock-fast".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    };
    manager.switch_session_agent(switch()).await?;
    manager.switch_session_agent(switch()).await?;

    let detail = manager
        .get_session_detail(&session.id, None, Some(100))
        .await?;
    assert_eq!(
        detail
            .events
            .iter()
            .filter(|e| matches!(e.event, Event::AgentSwitched { .. }))
            .count(),
        1
    );

    // 切换后的首轮执行失败：即使驱动已回传 external_id，交接上下文仍必须回滚保留
    manager
        .send_message(&session.id, "[FAIL] 首轮异常", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: false, .. })
    })
    .await?;

    // 重试发送：必须仍然携带 [会话交接上下文] 与「原始需求」
    run_ok(&manager, &mut rx, &session.id, "重试继续").await?;

    // 交接成功后的下一轮：不再重复附带交接上下文
    run_ok(&manager, &mut rx, &session.id, "后续正常对话").await?;

    let sent = log.lock().await.clone();
    assert!(sent.len() >= 4);
    assert!(sent[2].contains("[会话交接上下文]"));
    assert!(sent[2].contains("原始需求：请实现交接保护"));
    assert!(!sent[3].contains("[会话交接上下文]"));

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn pin_session_syncs_without_bumping_updated_at_and_clears_on_archive() -> TestResult {
    let Harness { manager, dir, .. } = harness().await?;
    let mut rx = manager.subscribe();
    let cwd = Some(dir.to_string_lossy().into_owned());
    let session = manager
        .create_session(mock_params(
            cwd,
            Some("置顶测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await?;
    let initial_updated_at = session.updated_at;

    let pinned = manager.pin_session(&session.id, true).await?;
    assert!(pinned.pinned_at.is_some());
    assert_eq!(pinned.updated_at, initial_updated_at);
    wait_event(&mut rx, |e| {
        matches!(e, Event::SessionUpdated { session: s } if s.id == session.id && s.pinned_at.is_some())
    })
    .await?;

    // 幂等重复置顶保留原时间戳，不修改 updated_at
    let pinned_again = manager.pin_session(&session.id, true).await?;
    assert_eq!(pinned_again.pinned_at, pinned.pinned_at);
    assert_eq!(pinned_again.updated_at, initial_updated_at);

    // 归档自动取消置顶，且归档会话禁止置顶
    let archived = manager
        .archive_session(&session.id, true, &LocalGitOps::new())
        .await?;
    assert!(archived.archived);
    assert!(archived.pinned_at.is_none());
    assert!(manager.pin_session(&session.id, true).await.is_err());

    // 恢复归档后可再次置顶并取消置顶
    let restored = manager
        .archive_session(&session.id, false, &LocalGitOps::new())
        .await?;
    assert!(!restored.archived);
    let p = manager.pin_session(&session.id, true).await?;
    assert!(p.pinned_at.is_some());
    let u = manager.pin_session(&session.id, false).await?;
    assert!(u.pinned_at.is_none());

    // 完成一轮对话自动置 unread=true，跨端 mark_session_read 消除未读且不改 updated_at
    run_ok(&manager, &mut rx, &session.id, "测一下已读同步").await?;
    let after_turn = manager.get_session_detail(&session.id, None, None).await?;
    assert!(after_turn.session.unread);
    let finished_at = after_turn.session.updated_at;

    let read = manager.mark_session_read(&session.id).await?;
    assert!(!read.unread);
    assert_eq!(read.updated_at, finished_at);
    wait_event(
        &mut rx,
        |e| matches!(e, Event::SessionUpdated { session: s } if s.id == session.id && !s.unread),
    )
    .await?;

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn dispatch_is_bound_to_owner_and_never_enters_user_queue() -> TestResult {
    use crate::sessions::{CreateChildParams, SessionError};
    use uuid::Uuid;
    let h = harness().await?;
    let m = &h.manager;
    let parent = m.create_session(mock_params(None, None, None)).await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            roster_row_id: "worker".into(),
            title: "任务".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Ask,
            cwd: None,
            worktree_branch: None,
            worktree_base_branch: None,
        })
        .await?;
    let id = Uuid::new_v4();
    assert!(
        m.dispatch_child_turn("other", &child.id, id, "错误派发")
            .await
            .is_err()
    );
    let mut rx = m.subscribe();
    m.dispatch_child_turn(&parent.id, &child.id, id, "block")
        .await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::TurnStarted {turn_id, ..} if turn_id == &id.to_string()),
    )
    .await?;
    assert!(matches!(
        m.dispatch_child_turn(&parent.id, &child.id, Uuid::new_v4(), "不得排入用户队列")
            .await,
        Err(SessionError::Busy)
    ));
    assert!(
        m.get_session_detail(&child.id, None, None)
            .await?
            .queue
            .is_empty()
    );
    m.interrupt_session(&child.id).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished {turn_id, interrupted: true, ..} if turn_id == &id.to_string())).await?;
    Ok(())
}

async fn wait_ok(rx: &mut EventRx) -> TestResult {
    wait_event(rx, |e| matches!(e, Event::TurnFinished { ok: true, .. })).await?;
    Ok(())
}

async fn send_hold(m: &SessionManager, rx: &mut EventRx, sid: &str, text: &str) -> TestResult {
    m.send_message(sid, text, Vec::new(), false).await?;
    wait_event(rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    Ok(())
}

async fn run_ok(m: &SessionManager, rx: &mut EventRx, sid: &str, text: &str) -> TestResult {
    m.send_message(sid, text, Vec::new(), false).await?;
    wait_ok(rx).await
}

struct CompactProbe(ProviderKind, LaunchLog);
struct CompactProbeSession(mpsc::UnboundedSender<DriverEvent>);

#[async_trait]
impl DriverSession for CompactProbeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let _ = self.0.send(DriverEvent::ExternalId {
            external_id: "cx-1".into(),
        });
        if input.text == "win" {
            let _ = self.0.send(DriverEvent::ContextWindow { limit: 258_400 });
        } else if input.text == "hold" {
            let _ = self.0.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-hold".into(),
                tool_name: "shell".into(),
                summary: "等待".into(),
                detail: None,
            });
            return Ok(());
        }
        let _ = self.0.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }
    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        let _ = self.0.send(DriverEvent::ContextWindow { limit: 400_000 });
        let _ = self.0.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_model(
        &self,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: bool,
        _: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn compact(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn stop(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for CompactProbe {
    fn kind(&self) -> ProviderKind {
        self.0
    }
    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.0,
            label: "Probe".into(),
            protocol: "Mock".into(),
            available: true,
            version: None,
            models: Vec::new(),
            default_model: Some("m-a".into()),
            native_steer: false,
            native_compact: true,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(self.0),
        }
    }
    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.1.lock().await.push((self.0, spec.auto_compact));
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((Box::new(CompactProbeSession(tx)), rx))
    }
}

#[tokio::test]
async fn codex_auto_compact_percent_lifecycle() -> TestResult {
    use ProviderKind as P;
    use std::collections::BTreeMap;
    let root = std::env::temp_dir().join(format!("mesh-pct-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await?;
    let launches = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ProviderRegistry::new();
    for kind in [P::Codex, P::Claude] {
        reg.register(Arc::new(CompactProbe(kind, Arc::clone(&launches))));
    }
    let m = SessionManager::new(
        Arc::new(SqliteStore::open_in_memory().await?),
        Arc::new(reg),
        root.clone(),
    );
    m.set_auto_compact(BTreeMap::from([
        (P::Codex, "85%".into()),
        (P::Claude, "85%".into()),
    ]))
    .await;
    let mut rx = m.subscribe();
    let params = |provider| CreateParams {
        provider,
        model: Some("m-a".into()),
        ..mock_params(None, None, None)
    };
    let cs = m.create_session(params(P::Claude)).await?;
    run_ok(&m, &mut rx, &cs.id, "hi").await?;
    let s = m.create_session(params(P::Codex)).await?;
    run_ok(&m, &mut rx, &s.id, "win").await?;
    assert_eq!(m.get_session(&s.id).await?.context_limit, 258_400);
    // 首轮窗口未知走原生默认；次轮已知窗口换算为 219640；第三轮复用不重开。
    run_ok(&m, &mut rx, &s.id, "next").await?;
    run_ok(&m, &mut rx, &s.id, "reuse").await?;
    // 空闲切模型后清空窗口并卸载旧驱动，新轮不沿用旧阈值。
    let switched = m.set_model(&s.id, "m-b", None, None, None, None).await?;
    assert_eq!(switched.context_limit, 0);
    assert!(m.driver_of(&s.id).await.is_none());
    send_hold(&m, &mut rx, &s.id, "hold").await?;
    // 运行中切回 m-a，旧轮收尾上报的 400_000 不得污染新模型窗口。
    m.set_model(&s.id, "m-a", None, None, None, None).await?;
    m.respond_approval(&s.id, "ap-hold", ApprovalDecision::Allow)
        .await?;
    wait_ok(&mut rx).await?;
    assert_eq!(m.get_session(&s.id).await?.context_limit, 0);
    // 保留关闭与旧绝对值。
    for (val, msg) in [("off", "off-turn"), ("900000", "abs-turn")] {
        m.set_auto_compact(BTreeMap::from([(P::Codex, val.into())]))
            .await;
        run_ok(&m, &mut rx, &s.id, msg).await?;
    }
    let want = vec![
        (P::Claude, Some("85%".into())),
        (P::Codex, None),
        (P::Codex, Some("219640".into())),
        (P::Codex, None),
        (P::Codex, Some("off".into())),
        (P::Codex, Some("900000".into())),
    ];
    assert_eq!(*launches.lock().await, want);
    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
