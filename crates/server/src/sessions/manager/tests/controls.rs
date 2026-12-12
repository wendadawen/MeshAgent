//! 会话控制行为验证：普通停止与暂停、停止全部并发暂停边界、子会话脱离独立继续、归档/恢复级联与脱离竞态。

mod boundary;
mod stop_race;
mod stop_race_harness;

use std::path::PathBuf;

use mesh_protocol::{CollabTurn, CollabTurnStatus, DecisionActor, TurnKind};
use tokio::sync::{Notify, broadcast};
use uuid::Uuid;

use super::extra::mock_params;
use super::*;
use crate::sessions::{CreateChildParams, SessionError};
use crate::storage::Store;
use crate::workspace::LocalGitOps;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type InterruptGate = (Arc<Notify>, Arc<Notify>);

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

async fn wait_done(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    interrupted: bool,
) -> Result<EventEnvelope, String> {
    wait_ev(rx, sid, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok,
                interrupted: got,
                ..
            } if *got == interrupted && (interrupted || *ok)
        )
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
            Some(wait_done(rx, child_id, false).await?.seq),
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

/// 最小可门控提问驱动：`"ask"` 触发阻塞提问；可选打断门控用于确定性验证并发暂停/恢复顺序。
struct QuestionDriver(Option<InterruptGate>);
struct QuestionSession {
    tx: mpsc::UnboundedSender<DriverEvent>,
    gate: Option<InterruptGate>,
}

impl QuestionSession {
    fn finish_text(&self, text: String, ok: bool, interrupted: bool) -> Result<(), ProviderError> {
        if !text.is_empty() {
            let _ = self.tx.send(DriverEvent::TextDelta { text });
        }
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok,
            interrupted,
            error: None,
            usage: None,
        });
        Ok(())
    }
}

#[async_trait]
impl DriverSession for QuestionSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let _ = self.tx.send(DriverEvent::ExternalId {
            external_id: "ext-q".into(),
        });
        if input.text == "ask" {
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-1".into(),
                prompt: "请确认方案".into(),
                options: vec![],
                items: vec![],
                deferred: false,
            });
            return Ok(());
        }
        self.finish_text(format!("q-echo:{}", input.text), true, false)
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn respond_question(&self, _: &str, answer: &str) -> Result<(), ProviderError> {
        self.finish_text(format!("answered:{answer}"), true, false)
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.notified().await;
        }
        self.finish_text(String::new(), false, true)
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
        Ok((
            Box::new(QuestionSession {
                tx,
                gate: self.0.clone(),
            }),
            rx,
        ))
    }
}

async fn question_manager(
    gate: Option<InterruptGate>,
) -> TestResult<(Arc<SessionManager>, Arc<SqliteStore>, PathBuf, PathBuf)> {
    let root = std::env::temp_dir().join(format!("mesh-ctrl-{}", Uuid::new_v4()));
    let (data_dir, work_dir) = (root.join("data"), root.join("work"));
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(QuestionDriver(gate)));
    let m = Arc::new(SessionManager::new(store.clone(), Arc::new(reg), data_dir));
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

    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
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
    wait_done(&mut rx, &parent.id, false).await?;

    assert!(h.store.is_auto_continue_paused(&parent.id).await?);
    for sid in [&child, &detached, &other.id] {
        assert_eq!(
            m.get_session(sid).await?.status,
            SessionStatus::WaitingApproval
        );
    }

    m.promote_queued_message(&parent.id, &held_id).await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    start_blocked(m, &mut rx, &parent.id).await?;
    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
    assert!(h.store.is_auto_continue_paused(&parent.id).await?);

    m.send_message(&parent.id, "user-continue", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);

    m.interrupt_session(&child).await?;
    wait_done(&mut rx, &child, true).await?;
    assert!(!h.store.is_auto_continue_paused(&parent.id).await?);
    assert!(!h.store.is_auto_continue_paused(&child).await?);

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}

#[tokio::test]
async fn interrupt_session_all_pauses_before_children_and_preserves_concurrent_resume() -> TestResult
{
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (m, store, root, work_dir) =
        question_manager(Some((Arc::clone(&entered), Arc::clone(&release)))).await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(&m, &parent.id, "子1", cwd.clone()).await?;
    let detached = spawn_child(&m, &parent.id, "脱离", cwd.clone()).await?;
    m.detach_session(&detached).await?;
    let independent = m.create_session(mock_params(cwd, None, None)).await?;

    // 无忙任务时返回 Idle 且正确回滚暂停；原已暂停时保持暂停不回滚。
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Idle)
    ));
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    store.set_auto_continue_paused(&parent.id, true).await?;
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Idle)
    ));
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    store.set_auto_continue_paused(&parent.id, false).await?;

    // 父空闲但子忙：父锁内即确立暂停，且并发用户恢复不会被收尾覆盖；脱离与独立会话不受影响。
    for sid in [&child, &detached, &independent.id] {
        m.send_message(sid, "ask", Vec::new(), false).await?;
        wait_ev(&mut rx, sid, |e| {
            matches!(e, Event::QuestionRequested { .. })
        })
        .await?;
    }
    let m_bg = Arc::clone(&m);
    let pid = parent.id.clone();
    let stop_task = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });

    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);

    m.send_message(&parent.id, "user-resume", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    release.notify_one();
    stop_task.await??;
    wait_done(&mut rx, &child, true).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(m.get_session(&child).await?.status, SessionStatus::Idle);
    for sid in [&detached, &independent.id] {
        assert_eq!(
            m.get_session(sid).await?.status,
            SessionStatus::WaitingApproval
        );
    }

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn detach_session_preserves_history_truncates_parent_scope_and_escalates() -> TestResult {
    let (m, store, root, work_dir) = question_manager(None).await?;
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
    let after_end = wait_done(&mut rx, &child, false).await?;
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
async fn archive_and_restore_cascade_attached_children_and_guard_detach_race() -> TestResult {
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
    let child_cwd = Some(child_dir.to_string_lossy().into_owned());
    let child = spawn_child(m, &parent.id, "直属子", child_cwd).await?;
    let detached = spawn_child(m, &parent.id, "独立子", cwd).await?;
    let stale_id = m.get_session(&detached).await?.id;
    start_blocked(m, &mut rx, &detached).await?;
    m.detach_session(&detached).await?;

    // 模拟旧归档快照追上正在运行的已脱离会话：锁内按归属核对跳过，不中断不归档不报失败。
    m.archive_attached_child(&stale_id, &parent.id).await?;
    let detached_still_live = m.get_session(&detached).await?;
    assert!(
        !detached_still_live.archived
            && detached_still_live.status == SessionStatus::WaitingApproval
    );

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
