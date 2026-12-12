//! 会话控制行为验证：普通停止与暂停、停止全部、子会话脱离独立继续、归档/恢复级联边界。

use std::path::PathBuf;

use mesh_protocol::{CollabTurn, CollabTurnStatus, DecisionActor, TurnKind};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::extra::mock_params;
use super::*;
use crate::sessions::{CreateChildParams, SessionError};
use crate::storage::Store;
use crate::workspace::LocalGitOps;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn wait_ev(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    mut pred: impl FnMut(&Event) -> bool,
) -> Result<EventEnvelope, String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match rx.recv().await {
                Ok(env) if env.session_id.as_deref() == Some(sid) && pred(&env.event) => {
                    return Ok(env);
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(err) => return Err(err.to_string()),
            }
        }
    })
    .await
    .map_err(|_| format!("等待会话 {sid} 事件超时"))?
}

async fn wait_interrupted(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
) -> Result<EventEnvelope, String> {
    wait_ev(rx, sid, |e| {
        matches!(
            e,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await
}

async fn wait_turn_ok(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
) -> Result<EventEnvelope, String> {
    wait_ev(rx, sid, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await
}

async fn spawn_child(
    m: &SessionManager,
    parent_id: &str,
    title: &str,
    cwd: Option<String>,
) -> TestResult<String> {
    Ok(m.create_child_session(CreateChildParams {
        id: Uuid::new_v4().to_string(),
        parent_id: parent_id.to_owned(),
        roster_row_id: "worker".into(),
        title: title.into(),
        provider: ProviderKind::Mock,
        model: "fake-model".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd,
        worktree_branch: None,
        worktree_base_branch: None,
        permission: PermissionMode::Ask,
    })
    .await?
    .id)
}

async fn start_blocked(
    m: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
) -> TestResult {
    m.send_message(sid, "block", Vec::new(), false).await?;
    wait_ev(rx, sid, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    Ok(())
}

/// 派发一轮并写入对应 `collab_turns` 记录；`wait_finish=true` 时等待完成并写 `Done`，否则写 `Running`。
async fn dispatch_collab_round(
    m: &SessionManager,
    store: &SqliteStore,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    pair: (&str, &str),
    round: u32,
    text: &str,
    wait_finish: bool,
) -> TestResult {
    let (parent_id, child_id) = pair;
    let tid = Uuid::new_v4();
    m.dispatch_child_turn(parent_id, child_id, tid, text)
        .await?;
    let start = wait_ev(
        rx,
        child_id,
        |e| matches!(e, Event::TurnStarted { turn_id, .. } if turn_id == &tid.to_string()),
    )
    .await?;
    let (status, end_seq) = if wait_finish {
        (
            CollabTurnStatus::Done,
            Some(wait_turn_ok(rx, child_id).await?.seq),
        )
    } else {
        (CollabTurnStatus::Running, None)
    };
    store
        .upsert_collab_turn(&CollabTurn {
            turn_id: tid.to_string(),
            parent_id: parent_id.to_owned(),
            child_id: child_id.to_owned(),
            round,
            status,
            start_seq: Some(start.seq),
            end_seq,
            summary: None,
            error: None,
            handled_at: None,
            created_at: i64::from(round) * 100,
            finished_at: end_seq.map(|_| i64::from(round) * 100 + 10),
        })
        .await?;
    Ok(())
}

/// 最小提问驱动：收到 `"ask"` 时发出阻塞式提问，用于验证脱离时 `awaiting_parent` 提问升级。
struct QuestionDriver;
struct QuestionSession(mpsc::UnboundedSender<DriverEvent>);

#[async_trait]
impl DriverSession for QuestionSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let _ = self.0.send(DriverEvent::ExternalId {
            external_id: "ext-q".into(),
        });
        let ev = if input.text == "ask" {
            DriverEvent::QuestionRequested {
                question_id: "q-1".into(),
                prompt: "请确认方案".into(),
                options: Vec::new(),
                items: Vec::new(),
                deferred: false,
            }
        } else {
            let _ = self.0.send(DriverEvent::TextDelta {
                text: format!("q-echo:{}", input.text),
            });
            DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            }
        };
        let _ = self.0.send(ev);
        Ok(())
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn respond_question(&self, _: &str, answer: &str) -> Result<(), ProviderError> {
        let _ = self.0.send(DriverEvent::TextDelta {
            text: format!("answered:{answer}"),
        });
        let _ = self.0.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        let _ = self.0.send(DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            usage: None,
        });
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
impl SessionDriver for QuestionDriver {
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
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((Box::new(QuestionSession(tx)), rx))
    }
}

async fn question_manager() -> TestResult<(SessionManager, Arc<SqliteStore>, PathBuf, PathBuf)> {
    let root = std::env::temp_dir().join(format!("mesh-ctrl-{}", Uuid::new_v4()));
    let (data_dir, work_dir) = (root.join("data"), root.join("work"));
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(QuestionDriver));
    let m = SessionManager::new(store.clone(), Arc::new(reg), data_dir);
    m.set_extra_mcp_provider(Arc::new(|_| Vec::new())).await;
    Ok((m, store, root, work_dir))
}

#[tokio::test]
async fn interrupt_pauses_parent_only_and_user_resume_clears_pause() -> TestResult {
    let h = harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = Some(h.dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "子1", cwd.clone()).await?;
    let detached = spawn_child(m, &parent.id, "独立子", cwd.clone()).await?;
    m.detach_session(&detached).await?;
    let other = m.create_session(mock_params(cwd, None, None)).await?;

    for sid in [&parent.id, &child, &detached, &other.id] {
        start_blocked(m, &mut rx, sid).await?;
    }
    let (queued, held_id) = m
        .send_message(&parent.id, "held", Vec::new(), false)
        .await?;
    assert!(queued);
    let held_id = held_id.ok_or("缺少排队消息 ID")?;
    assert!(
        m.send_system_message(&parent.id, "timer-wake".into())
            .await?
    );

    // 普通停止：仅停主会话并置位暂停，子/独立/系统提醒均不被误停。
    m.interrupt_session(&parent.id).await?;
    wait_interrupted(&mut rx, &parent.id).await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(
            e,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_turn_ok(&mut rx, &parent.id).await?;

    assert!(h.store.is_auto_continue_paused(&parent.id).await?);
    for sid in [&child, &detached, &other.id] {
        assert_eq!(
            m.get_session(sid).await?.status,
            SessionStatus::WaitingApproval
        );
    }

    // 提升排队消息解除暂停；再次停止后用户主动发消息也解除暂停；停子会话不改父暂停态。
    m.promote_queued_message(&parent.id, &held_id).await?;
    wait_turn_ok(&mut rx, &parent.id).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    start_blocked(m, &mut rx, &parent.id).await?;
    m.interrupt_session(&parent.id).await?;
    wait_interrupted(&mut rx, &parent.id).await?;
    assert!(h.store.is_auto_continue_paused(&parent.id).await?);

    m.send_message(&parent.id, "user-continue", Vec::new(), false)
        .await?;
    wait_turn_ok(&mut rx, &parent.id).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    m.interrupt_session(&child).await?;
    wait_interrupted(&mut rx, &child).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);
    assert!(!h.store.is_auto_continue_paused(&child).await?);

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}

#[tokio::test]
async fn interrupt_session_all_stops_attached_children_even_when_parent_idle() -> TestResult {
    let h = harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = Some(h.dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child1 = spawn_child(m, &parent.id, "子1", cwd.clone()).await?;
    let child2 = spawn_child(m, &parent.id, "子2", cwd.clone()).await?;
    let detached = spawn_child(m, &parent.id, "脱离", cwd.clone()).await?;
    m.detach_session(&detached).await?;
    let independent = m.create_session(mock_params(cwd, None, None)).await?;

    // 父空闲但直属子1/子2忙：停止全部成功并置位父暂停，不影响脱离会话和独立会话。
    for sid in [&child1, &child2, &detached, &independent.id] {
        start_blocked(m, &mut rx, sid).await?;
    }
    m.interrupt_session_all(&parent.id).await?;
    wait_interrupted(&mut rx, &child1).await?;
    wait_interrupted(&mut rx, &child2).await?;

    assert!(h.store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(m.get_session(&child1).await?.status, SessionStatus::Idle);
    assert_eq!(m.get_session(&child2).await?.status, SessionStatus::Idle);
    assert_eq!(
        m.get_session(&detached).await?.status,
        SessionStatus::WaitingApproval
    );
    assert_eq!(
        m.get_session(&independent.id).await?.status,
        SessionStatus::WaitingApproval
    );

    // 父与全部直属子均空闲时返回 Idle；父与直属子同时忙时一并打断。
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Idle)
    ));
    start_blocked(m, &mut rx, &parent.id).await?;
    start_blocked(m, &mut rx, &child1).await?;
    m.interrupt_session_all(&parent.id).await?;
    wait_interrupted(&mut rx, &parent.id).await?;
    wait_interrupted(&mut rx, &child1).await?;
    assert_eq!(
        m.get_session(&independent.id).await?.status,
        SessionStatus::WaitingApproval
    );

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}

#[tokio::test]
async fn detach_session_preserves_history_truncates_parent_scope_and_escalates() -> TestResult {
    let (m, store, root, work_dir) = question_manager().await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(&m, &parent.id, "分析", cwd.clone()).await?;
    dispatch_collab_round(
        &m,
        &store,
        &mut rx,
        (&parent.id, &child),
        1,
        "round-1",
        true,
    )
    .await?;
    dispatch_collab_round(&m, &store, &mut rx, (&parent.id, &child), 2, "ask", false).await?;
    let q_env = wait_ev(
        &mut rx,
        &child,
        |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;

    let detached = m.detach_session(&child).await?;
    assert_eq!((detached.parent_id, detached.cwd), (None, cwd));
    assert_eq!(detached.external_id.as_deref(), Some("ext-q"));
    assert_eq!(detached.status, SessionStatus::WaitingApproval);
    wait_ev(&mut rx, &child, |e| {
        matches!(e, Event::RequestEscalated { request_id, is_question: true } if request_id == "q-1")
    })
    .await?;

    assert_eq!(
        store.get_session(&child).await?.and_then(|s| s.parent_id),
        None
    );
    assert!(
        store
            .list_child_sessions(&parent.id, false)
            .await?
            .is_empty()
    );
    for err in [
        m.respond_question_as(&child, "q-1", "父代答", DecisionActor::ParentSession)
            .await
            .err(),
        m.dispatch_child_turn(&parent.id, &child, Uuid::new_v4(), "越权")
            .await
            .err(),
        m.detach_session(&child).await.err(),
        m.detach_session(&parent.id).await.err(),
    ] {
        assert!(matches!(err, Some(SessionError::InvalidInput(_))));
    }

    m.respond_question_as(&child, "q-1", "按方案A", DecisionActor::Human)
        .await?;
    let after_end = wait_turn_ok(&mut rx, &child).await?;
    let turns = store
        .list_collab_turns(&parent.id, Some(&child), false)
        .await?;
    assert_eq!(turns.len(), 2);
    assert!(turns.iter().all(|t| t.handled_at.is_some()));
    assert_eq!(turns[1].status, CollabTurnStatus::Interrupted);
    let cutoff = turns[1].end_seq.ok_or("缺少截断序号")?;
    assert!(cutoff >= q_env.seq && cutoff < after_end.seq);

    let parent_view = store
        .list_session_events_range(&child, turns[1].start_seq, turns[1].end_seq, 50)
        .await?;
    assert!(
        !parent_view.iter().any(|e| {
            matches!(&e.event, Event::TextDelta { text } if text.contains("answered:"))
        })
    );
    let full = m.get_session_detail(&child, None, None).await?;
    assert!(
        full.events
            .iter()
            .any(|e| { matches!(&e.event, Event::TextDelta { text } if text.contains("round-1")) })
    );
    assert!(full.events.iter().any(|e| {
        matches!(&e.event, Event::TextDelta { text } if text.contains("answered:按方案A"))
    }));

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn archive_and_restore_cascade_attached_children_without_touching_detached_or_files()
-> TestResult {
    let h = harness().await?;
    let (m, git, mut rx) = (&h.manager, LocalGitOps::new(), h.manager.subscribe());
    let child_dir = h.dir.join("child-work");
    tokio::fs::create_dir_all(&child_dir).await?;
    let marker = child_dir.join("keep.txt");
    tokio::fs::write(&marker, "未合并成果").await?;

    let cwd = Some(h.dir.to_string_lossy().into_owned());
    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(
        m,
        &parent.id,
        "直属子",
        Some(child_dir.to_string_lossy().into_owned()),
    )
    .await?;
    let detached = spawn_child(m, &parent.id, "独立子", cwd).await?;
    m.detach_session(&detached).await?;

    start_blocked(m, &mut rx, &parent.id).await?;
    dispatch_collab_round(
        m,
        &h.store,
        &mut rx,
        (&parent.id, &child),
        1,
        "done-round",
        true,
    )
    .await?;
    dispatch_collab_round(
        m,
        &h.store,
        &mut rx,
        (&parent.id, &child),
        2,
        "block",
        false,
    )
    .await?;
    start_blocked(m, &mut rx, &detached).await?;

    // 归档父会话：停主与直属子、闭合/标记协作已处理、保留工作目录与成果、不影响脱离会话。
    let archived = m.archive_session(&parent.id, true, &git).await?;
    assert!(archived.archived && archived.status == SessionStatus::Idle);
    assert!(m.driver_of(&parent.id).await.is_none());
    let child_after = m.get_session(&child).await?;
    assert!(child_after.archived && child_after.status == SessionStatus::Idle);
    assert!(m.driver_of(&child).await.is_none());
    assert_eq!(tokio::fs::read_to_string(&marker).await?, "未合并成果");
    assert!(
        h.store
            .list_collab_turns(&parent.id, None, true)
            .await?
            .is_empty()
    );
    let detached_after = m.get_session(&detached).await?;
    assert!(!detached_after.archived && detached_after.status == SessionStatus::WaitingApproval);

    assert!(matches!(
        m.archive_session(&child, false, &git).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.detach_session(&child).await,
        Err(SessionError::Archived)
    ));

    // 恢复父会话：级联恢复直属子为 Idle，不重跑且保持已处理，目录与文件完好。
    let log_before = h.log.lock().await.len();
    let restored = m.archive_session(&parent.id, false, &git).await?;
    assert!(!restored.archived && restored.status == SessionStatus::Idle);
    let child_restored = m.get_session(&child).await?;
    assert!(!child_restored.archived && child_restored.status == SessionStatus::Idle);
    assert!(m.driver_of(&child).await.is_none());
    assert_eq!(h.log.lock().await.len(), log_before);
    assert!(
        h.store
            .list_collab_turns(&parent.id, None, true)
            .await?
            .is_empty()
    );
    assert_eq!(tokio::fs::read_to_string(&marker).await?, "未合并成果");

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}
