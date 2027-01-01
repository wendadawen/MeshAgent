//! 协作控制停止竞态与归属/归档边界测试：`interrupt_session_all` 完成重叠、锁内归属复核与禁单归档子会话。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{CollabTurnStatus, Event, PermissionMode, ProviderKind, SessionStatus};
use tokio::sync::Notify;
use uuid::Uuid;

use super::super::extra::mock_params;
use super::{TestResult, question_hub, spawn_child, start_blocked, wait_done, wait_ev};
use crate::sessions::test_support::events::batch_prompt;
use crate::sessions::test_support::mock_delegation_map;
use crate::sessions::{CreateChildParams, SessionError};

async fn start_dispatched_ask(
    m: &crate::sessions::SessionManager,
    rx: &mut tokio::sync::broadcast::Receiver<mesh_protocol::EventEnvelope>,
    parent_id: &str,
    child_id: &str,
) -> TestResult<Uuid> {
    let tid = Uuid::new_v4();
    m.dispatch_collab_turn(parent_id, child_id, tid, "ask")
        .await?;
    wait_ev(rx, child_id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    Ok(tid)
}

#[tokio::test]
async fn stop_all_keeps_pause_and_readable_result_when_last_child_finishes_mid_stop() -> TestResult
{
    let hub = question_hub(None).await?;
    hub.set_delegated(mock_delegation_map(&["fake-model"]))
        .await?;
    let (m, store) = (&hub.manager, &hub.store);
    let mut rx = m.subscribe();
    let cwd = hub.cwd();

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "最后子项", cwd).await?;
    let tid = start_dispatched_ask(m, &mut rx, &parent.id, &child).await?;
    assert_eq!(m.get_session(&parent.id).await?.status, SessionStatus::Idle);
    assert_eq!(
        m.get_session(&child).await?.status,
        SessionStatus::WaitingApproval
    );

    // 阶段一：父锁内已确认存在运行中子项并确立暂停，随后释放父锁。
    let prepared = m
        .prepare_interrupt_all(&parent.id, m.observed_turn(&parent.id).await?.as_deref())
        .await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);

    // 阶段一与阶段二之间：最后子项先自然完成，且尝试自动续跑被暂停拦截。
    m.respond_question(&child, "q-1", "子项已完成结果").await?;
    wait_done(&mut rx, &child, false).await?;
    let blocked = m
        .try_collab_continue_batch(&parent.id, |items| batch_prompt("merge", items))
        .await?;
    assert!(blocked.is_empty());

    // 阶段二：遍历子项发现均已空闲，仍返回 Ok 并保持暂停、不回滚、不误唤醒，结果完整可查。
    m.finish_interrupt_all(prepared).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(m.get_session(&parent.id).await?.status, SessionStatus::Idle);
    assert!(
        m.try_collab_continue_batch(&parent.id, |items| batch_prompt("late", items))
            .await?
            .is_empty()
    );

    let output = m
        .read_collab_turn(&parent.id, &child, Some(&tid.to_string()), None)
        .await?;
    assert_eq!(output.turn.status, CollabTurnStatus::Done);
    assert!(output.turn.handled_at.is_none());
    assert!(output.text.contains("子项已完成结果"));
    let children = m.list_collab_children(&parent.id).await?;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].turns.len(), 1);
    assert_eq!(children[0].turns[0].status, CollabTurnStatus::Done);
    let events = m
        .list_collab_turn_events(&parent.id, &child, &tid.to_string(), None, 50)
        .await?;
    assert!(!events.is_empty());

    // 用户主动继续后解除暂停，未处理结果可正常被承接而不悬空。
    m.send_message(&parent.id, "用户继续", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    let consumed = m
        .try_collab_continue_batch(&parent.id, |items| batch_prompt("resumed", items))
        .await?;
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].turn_id, tid.to_string());
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(
        m.try_collab_continue_batch(&parent.id, |items| batch_prompt("again", items))
            .await?
            .is_empty()
    );

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stop_all_natural_finish_preserves_later_user_resume_and_stop() -> TestResult {
    let hub = question_hub(None).await?;
    hub.set_delegated(mock_delegation_map(&["fake-model"]))
        .await?;
    let (m, store) = (&hub.manager, &hub.store);
    let mut rx = m.subscribe();
    let cwd = hub.cwd();

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "子项", cwd).await?;

    // 场景 A：阶段一置暂停后，用户发消息恢复且最后子项自然完成 -> 阶段二不覆盖恢复。
    start_dispatched_ask(m, &mut rx, &parent.id, &child).await?;
    let prepared = m
        .prepare_interrupt_all(&parent.id, m.observed_turn(&parent.id).await?.as_deref())
        .await?;
    m.send_message(&parent.id, "user-resume", Vec::new(), false)
        .await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    m.respond_question(&child, "q-1", "done-a").await?;
    wait_done(&mut rx, &child, false).await?;
    m.finish_interrupt_all(prepared).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    // 场景 B：阶段一置暂停后，用户先恢复再发起单会话停止，最后子项自然完成 -> 阶段二不覆盖后来的停止。
    start_dispatched_ask(m, &mut rx, &parent.id, &child).await?;
    let prepared = m
        .prepare_interrupt_all(&parent.id, m.observed_turn(&parent.id).await?.as_deref())
        .await?;
    m.send_message(&parent.id, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);

    m.respond_question(&child, "q-1", "done-b").await?;
    wait_done(&mut rx, &child, false).await?;
    m.finish_interrupt_all(prepared).await?;
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    assert!(
        m.try_collab_continue_batch(&parent.id, |items| { batch_prompt("blocked", items) })
            .await?
            .is_empty()
    );

    // 场景 C：阶段一置暂停后，用户通过提升排队消息恢复且最后子项自然完成 -> 阶段二不覆盖恢复。
    m.send_message(&parent.id, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let (queued, qid) = m
        .send_message(&parent.id, "promoted-resume", Vec::new(), false)
        .await?;
    assert!(queued);
    let qid = qid.ok_or("缺少排队消息 ID")?;
    m.interrupt_session(&parent.id).await?;
    wait_done(&mut rx, &parent.id, true).await?;
    store.set_auto_continue_paused(&parent.id, false).await?;

    start_dispatched_ask(m, &mut rx, &parent.id, &child).await?;
    let prepared = m
        .prepare_interrupt_all(&parent.id, m.observed_turn(&parent.id).await?.as_deref())
        .await?;
    m.promote_queued_message(&parent.id, &qid).await?;
    wait_done(&mut rx, &parent.id, false).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    m.respond_question(&child, "q-1", "done-c").await?;
    wait_done(&mut rx, &child, false).await?;
    m.finish_interrupt_all(prepared).await?;
    assert!(!store.is_auto_continue_paused(&parent.id).await?);

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stop_all_idle_with_unhandled_result_and_parent_interrupt_failure() -> TestResult {
    let hub = question_hub(None).await?;
    hub.set_delegated(mock_delegation_map(&["fake-model"]))
        .await?;
    let (m, store) = (&hub.manager, &hub.store);
    let mut rx = m.subscribe();
    let cwd = hub.cwd();

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child = spawn_child(m, &parent.id, "空闲子项", cwd.clone()).await?;
    let other = m.create_session(mock_params(cwd, None, None)).await?;

    // 制造一条已完成未处理的协作结果，并让无关独立会话保持忙碌。
    m.dispatch_collab_turn(&parent.id, &child, Uuid::new_v4(), "done-before-stop")
        .await?;
    wait_done(&mut rx, &child, false).await?;
    m.send_message(&other.id, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &other.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;

    // 父与直属子均空闲时：返回 Idle、不触碰暂停标记、不误停独立会话。
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Idle)
    ));
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(
        m.get_session(&other.id).await?.status,
        SessionStatus::WaitingApproval
    );

    // 父忙碌、无忙碌子且父驱动不可用导致打断失败：原未暂停时父锁内回滚；原已暂停时保留暂停。
    m.send_message(&parent.id, "ask", Vec::new(), false).await?;
    wait_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let parent_live = m
        .lives
        .lock()
        .await
        .get(&parent.id)
        .cloned()
        .ok_or("缺少父会话 live")?;
    let saved_driver = parent_live.inner.lock().await.driver.take();
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Provider(_))
    ));
    assert!(!store.is_auto_continue_paused(&parent.id).await?);
    assert_eq!(
        m.get_session(&parent.id).await?.status,
        SessionStatus::WaitingApproval
    );

    store.set_auto_continue_paused(&parent.id, true).await?;
    assert!(matches!(
        m.interrupt_session_all(&parent.id).await,
        Err(SessionError::Provider(_))
    ));
    assert!(store.is_auto_continue_paused(&parent.id).await?);
    parent_live.inner.lock().await.driver = saved_driver;

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn interrupt_owned_child_rechecks_ownership_and_isolates_unrelated() -> TestResult {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let hub = question_hub(Some((Arc::clone(&entered), Arc::clone(&release)))).await?;
    let (m, store) = (&hub.manager, &hub.store);
    let mut rx = m.subscribe();
    let cwd = hub.cwd();

    let parent_a = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let parent_b = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_a = spawn_child(m, &parent_a.id, "A直属子", cwd.clone()).await?;
    let independent = m.create_session(mock_params(cwd, None, None)).await?;

    for sid in [&child_a, &independent.id] {
        m.send_message(sid, "ask", Vec::new(), false).await?;
        wait_ev(&mut rx, sid, |e| {
            matches!(e, Event::QuestionRequested { .. })
        })
        .await?;
    }

    // 跨父与独立会话均被锁内拒绝，绝不误停或暂停其自动继续。
    for (caller, target) in [(&parent_b.id, &child_a), (&parent_a.id, &independent.id)] {
        assert!(matches!(
            m.interrupt_owned_child(caller, target).await,
            Err(SessionError::InvalidInput(_))
        ));
    }
    assert!(!store.is_auto_continue_paused(&independent.id).await?);
    for sid in [&child_a, &independent.id] {
        assert_eq!(
            m.get_session(sid).await?.status,
            SessionStatus::WaitingApproval
        );
    }

    // `interrupt_session_all` 仅停直属子会话，不影响无关独立会话。
    let m_bg = Arc::clone(m);
    let pid = parent_a.id.clone();
    let stop_all = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });
    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;
    release.notify_one();
    stop_all.await??;
    wait_done(&mut rx, &child_a, true).await?;
    assert_eq!(m.get_session(&child_a).await?.status, SessionStatus::Idle);
    assert_eq!(
        m.get_session(&independent.id).await?.status,
        SessionStatus::WaitingApproval
    );
    assert!(!store.is_auto_continue_paused(&independent.id).await?);

    // 仍归属但已空闲的子会话返回 Idle，不修改父暂停标记。
    store.set_auto_continue_paused(&parent_a.id, false).await?;
    assert!(matches!(
        m.interrupt_owned_child(&parent_a.id, &child_a).await,
        Err(SessionError::Idle)
    ));
    assert!(!store.is_auto_continue_paused(&parent_a.id).await?);

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn owned_child_question_and_escalate_recheck_ownership_and_archive() -> TestResult {
    let hub = question_hub(None).await?;
    let m = &hub.manager;
    let mut rx = m.subscribe();
    let cwd = hub.cwd();

    let parent_a = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let parent_b = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_a = spawn_child(m, &parent_a.id, "A子", cwd.clone()).await?;
    let child_b = spawn_child(m, &parent_b.id, "B子", cwd).await?;

    m.set_delegated_models(mock_delegation_map(&["fake-model"]))
        .await;
    for (pid, cid) in [(&parent_a.id, &child_a), (&parent_b.id, &child_b)] {
        m.dispatch_collab_turn(pid, cid, Uuid::new_v4(), "ask")
            .await?;
        wait_ev(
            &mut rx,
            cid,
            |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
        )
        .await?;
    }

    // 跨父代答与上报均在子锁内被拒，不得改变 A 子待父状态。
    assert!(matches!(
        m.respond_owned_child_question(&parent_b.id, &child_a, "q-1", "跨父代答")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.escalate_owned_child_request(&parent_b.id, &child_a, "q-1")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(
        m.get_session_detail(&child_a, None)
            .await?
            .pending_questions
            .iter()
            .any(|q| q.id == "q-1" && q.awaiting_parent)
    );

    // A 父正常代答生效。
    m.respond_owned_child_question(&parent_a.id, &child_a, "q-1", "A父代答")
        .await?;
    wait_done(&mut rx, &child_a, false).await?;

    // B 父正常上报后无权再代答；再次上报幂等返回 Ok(false)。
    assert!(
        m.escalate_owned_child_request(&parent_b.id, &child_b, "q-1")
            .await?
    );
    assert!(
        !m.escalate_owned_child_request(&parent_b.id, &child_b, "q-1")
            .await?
    );
    assert!(matches!(
        m.respond_owned_child_question(&parent_b.id, &child_b, "q-1", "升级后抢答")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    m.respond_question(&child_b, "q-1", "B人工答复").await?;
    wait_done(&mut rx, &child_b, false).await?;

    // 父归档级联子归档后，停止/代答/上报均被拒绝。
    m.archive_session(&parent_b.id, true).await?;
    assert!(matches!(
        m.interrupt_owned_child(&parent_b.id, &child_b).await,
        Err(SessionError::Archived)
    ));
    assert!(matches!(
        m.respond_owned_child_question(&parent_b.id, &child_b, "q-1", "归档代答")
            .await,
        Err(SessionError::Archived)
    ));
    assert!(matches!(
        m.escalate_owned_child_request(&parent_b.id, &child_b, "q-1")
            .await,
        Err(SessionError::Archived)
    ));

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn archive_forbids_direct_child_and_preserves_legacy_workspace() -> TestResult {
    let h = super::super::harness().await?;
    let (m, mut rx) = (&h.manager, h.manager.subscribe());
    let cwd = h.cwd();

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let legacy_child_id = Uuid::new_v4().to_string();
    let legacy_cwd = h.work_dir.join("legacy-user-dir");
    let legacy_wt_dir = h
        .work_dir
        .join("sessions")
        .join(&legacy_child_id)
        .join("worktree");
    tokio::fs::create_dir_all(&legacy_cwd).await?;
    tokio::fs::create_dir_all(&legacy_wt_dir).await?;
    let cwd_file = legacy_cwd.join("uncommitted.txt");
    let wt_file = legacy_wt_dir.join("legacy-branch-work.txt");
    tokio::fs::write(&cwd_file, "保留旧用户目录改动").await?;
    tokio::fs::write(&wt_file, "保留旧版隔离目录未合并改动").await?;

    let legacy_child = m
        .create_child_session(CreateChildParams {
            id: legacy_child_id.clone(),
            parent_id: parent.id.clone(),
            title: "旧版带目录子会话".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(legacy_cwd.to_string_lossy().into_owned()),
            permission: PermissionMode::Ask,
        })
        .await?;
    let other = m.create_session(mock_params(cwd, None, None)).await?;
    start_blocked(m, &mut rx, &legacy_child.id).await?;

    // 禁止单独归档附属子会话，且不得停掉子会话。
    assert!(matches!(
        m.archive_session(&legacy_child.id, true).await,
        Err(SessionError::InvalidInput(_))
    ));
    let still_active = m.get_session(&legacy_child.id).await?;
    assert!(!still_active.archived && still_active.status == SessionStatus::WaitingApproval);

    // 归档主会话级联停机并归档附属子会话，旧目录与文件完好保留，且会话结构不再带已删分支字段。
    let archived_parent = m.archive_session(&parent.id, true).await?;
    assert!(archived_parent.archived);
    let archived_child = m.get_session(&legacy_child.id).await?;
    assert!(archived_child.archived && archived_child.status == SessionStatus::Idle);
    assert_eq!(
        archived_child.cwd.as_deref(),
        Some(legacy_cwd.to_string_lossy().as_ref())
    );
    let child_json = serde_json::to_value(&archived_child)?;
    for removed in [
        "worktree_branch",
        "worktree_base_branch",
        "roster_row_id",
        "roster",
    ] {
        assert!(child_json.get(removed).is_none());
    }
    assert_eq!(
        tokio::fs::read_to_string(&cwd_file).await?,
        "保留旧用户目录改动"
    );
    assert_eq!(
        tokio::fs::read_to_string(&wt_file).await?,
        "保留旧版隔离目录未合并改动"
    );
    assert!(!m.get_session(&other.id).await?.archived);

    // 已归档附属子会话仍禁止单独归档或单独恢复。
    assert!(matches!(
        m.archive_session(&legacy_child.id, true).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.archive_session(&legacy_child.id, false).await,
        Err(SessionError::InvalidInput(_))
    ));

    // 无关独立会话可单独归档与恢复。
    assert!(m.archive_session(&other.id, true).await?.archived);
    assert!(!m.archive_session(&other.id, false).await?.archived);

    // 恢复主会话级联恢复旧版子会话，工作目录与未合并文件仍完好。
    let restored = m.archive_session(&parent.id, false).await?;
    assert!(!restored.archived);
    assert!(!m.get_session(&legacy_child.id).await?.archived);
    assert_eq!(
        tokio::fs::read_to_string(&cwd_file).await?,
        "保留旧用户目录改动"
    );
    assert_eq!(
        tokio::fs::read_to_string(&wt_file).await?,
        "保留旧版隔离目录未合并改动"
    );

    m.shutdown_all().await;
    Ok(())
}
