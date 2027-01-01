//! 未读状态（含出错会话红点与点击已读消除）与发消息合批落盘单测。

use super::extra::mock_params;
use super::*;
use crate::sessions::CreateChildParams;
use crate::sessions::live::LiveSession;
use mesh_protocol::Session;
use uuid::Uuid;

#[tokio::test]
async fn errored_top_level_session_marks_unread_and_clears_on_read_while_interrupted_and_child_stay_read()
-> Result<(), String> {
    let h = harness().await?;
    let mut rx = h.manager.subscribe();
    let parent = h
        .manager
        .create_session(mock_params(None, Some("出错未读测试".into()), None))
        .await
        .map_err(|e| e.to_string())?;

    // 1. 顶层会话回合出错（非打断、未归档）必须标为未读且状态为 Error。
    h.manager
        .send_message(&parent.id, "[FAIL] 触发出错", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                ..
            }
        )
    })
    .await?;
    let errored = h
        .manager
        .get_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(errored.status, SessionStatus::Error);
    assert!(errored.unread, "顶层出错会话必须置 unread = true");

    // 点开会话调用 mark_session_read 后消除未读红点并广播 SessionUpdated。
    let read = h
        .manager
        .mark_session_read(&parent.id, errored.updated_at)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!read.unread);
    wait_event(
        &mut rx,
        |e| matches!(e, Event::SessionUpdated { session } if session.id == parent.id && !session.unread),
    )
    .await?;

    // 2. 手动打断不置未读。
    h.manager
        .send_message(&parent.id, "block", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    h.manager
        .interrupt_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    let interrupted = h
        .manager
        .get_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(interrupted.status, SessionStatus::Idle);
    assert!(!interrupted.unread, "被打断会话不得置未读");

    // 3. 附着子会话出错不置未读（维持协作不变量）。
    let child = h
        .manager
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "出错子会话".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Auto,
            cwd: None,
        })
        .await
        .map_err(|e| e.to_string())?;
    h.manager
        .send_message(&child.id, "[FAIL] 子会话出错", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                ..
            }
        )
    })
    .await?;
    let child_after = h
        .manager
        .get_session(&child.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(child_after.status, SessionStatus::Error);
    assert!(!child_after.unread, "附着子会话出错不得置未读");

    // 4. 已归档顶层会话即使 finish_turn_state(false, false) 也不置未读。
    let archived = Session {
        archived: true,
        status: SessionStatus::Running,
        ..errored
    };
    let live = LiveSession::new(archived);
    {
        let mut st = live.inner.lock().await;
        st.begin_test_turn("t-arch");
        let finished = st
            .finish_turn_state(false, false)
            .ok_or("finish_turn_state 返回 None")?;
        assert!(!finished.session.unread);
    }

    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn send_message_atomically_clears_paused_flag_and_preserves_event_order() -> Result<(), String>
{
    let h = harness().await?;
    let mut rx = h.manager.subscribe();
    let session = h
        .manager
        .create_session(mock_params(None, Some("合批落盘测试".into()), None))
        .await
        .map_err(|e| e.to_string())?;
    h.store
        .set_auto_continue_paused(&session.id, true)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        h.store
            .is_auto_continue_paused(&session.id)
            .await
            .map_err(|e| e.to_string())?
    );

    h.manager
        .send_message(&session.id, "合批消息", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    assert!(
        !h.store
            .is_auto_continue_paused(&session.id)
            .await
            .map_err(|e| e.to_string())?
    );
    let events = h
        .store
        .list_session_events_before(&session.id, None, 20)
        .await
        .map_err(|e| e.to_string())?;
    let pos_updated = events
        .iter()
        .position(|e| matches!(&e.event, Event::SessionUpdated { session: s } if s.status == SessionStatus::Running))
        .ok_or("缺少 Running SessionUpdated")?;
    let pos_user = events
        .iter()
        .position(|e| matches!(&e.event, Event::UserMessage { text, .. } if text == "合批消息"))
        .ok_or("缺少 UserMessage")?;
    let pos_started = events
        .iter()
        .position(|e| matches!(&e.event, Event::TurnStarted { .. }))
        .ok_or("缺少 TurnStarted")?;
    assert!(pos_updated < pos_user && pos_user < pos_started);

    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stale_running_and_unread_snapshots_cannot_overwrite_or_broadcast_after_read()
-> Result<(), Box<dyn std::error::Error>> {
    let h = harness().await?;
    let m = &h.manager;
    let session = m.create_session(mock_params(None, None, None)).await?;
    let live = m.live_for(&session.id).await?;
    // 先捕获运行中与未读两个快照，模拟释放 inner 后旧任务被挂起、已读抢先提交。
    let ((running_rev, running), finished) = {
        let mut state = live.inner.lock().await;
        state.session.status = SessionStatus::Running;
        state.begin_test_turn("逆序测试");
        state.session.external_id = Some("原生线程".into());
        let running = state.snapshot();
        let finished = state.finish_turn_state(true, false).ok_or("缺少收尾快照")?;
        (running, finished)
    };
    assert!(finished.session.unread && finished.rev > running_rev);
    let stale = m
        .mark_session_read(&session.id, finished.session.updated_at - 1)
        .await?;
    assert!(stale.unread, "补发的旧版已读不能清除新结果");
    let read = m
        .mark_session_read(&session.id, finished.session.updated_at)
        .await?;
    assert!(!read.unread && read.status == SessionStatus::Idle);
    let last_seq = h.store.latest_seq().await?;
    let mut rx = m.subscribe();
    live.persist_snapshot(&m.engine, finished.rev, &finished.session, None)
        .await?;
    live.persist_snapshot(&m.engine, running_rev, &running, None)
        .await?;
    assert_eq!(h.store.get_session(&session.id).await?, Some(read.clone()));
    assert_eq!(
        m.mark_session_read(&session.id, read.updated_at).await?,
        read
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(h.store.latest_seq().await?, last_seq);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn failed_turn_reserve_does_not_clobber_concurrent_mark_session_read()
-> Result<(), Box<dyn std::error::Error>> {
    let h = harness().await?;
    let m = Arc::clone(&h.manager);
    let session = m.create_session(mock_params(None, None, None)).await?;
    let live = m.live_for(&session.id).await?;
    // 在计时前创建冷启动目录，等待窗口只观察会话锁的交错。
    m.engine.resolve_working_dir(&session).await?;
    // 预置未读状态并落盘，模拟一轮结束后等待用户阅读。
    {
        let mut state = live.inner.lock().await;
        state.session.unread = true;
        let (rev, snap) = state.snapshot();
        drop(state);
        live.persist_snapshot(&m.engine, rev, &snap, None).await?;
    }
    assert!(m.get_session(&session.id).await?.unread);

    // 精确复现并发交错：reserve_turn 拿到 persist_gate 并克隆含故障字段的快照后卡在 publish_lock，
    // 期间 mark_session_read 修改内存 unread=false 并排队等 persist_gate。
    live.inner.lock().await.session.context_used = Some(u64::MAX);
    let pub_guard = m.engine.publish_lock.lock().await;
    let send_task = tokio::spawn({
        let (m, sid) = (Arc::clone(&m), session.id.clone());
        async move {
            m.send_message(&sid, "必然写库失败", Vec::new(), false)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !send_task.is_finished() && live.persist_gate.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "等待 reserve_turn 获取 persist_gate 超时")?;
    assert!(!send_task.is_finished(), "send_task 在放行前意外提前结束");
    // 清除内存故障字段使并发 mark_session_read 构造出合法快照，并在 persist_gate 上排队。
    live.inner.lock().await.session.context_used = None;
    let read_task = tokio::spawn({
        let (m, sid) = (Arc::clone(&m), session.id.clone());
        async move { m.mark_session_read(&sid, session.updated_at).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !read_task.is_finished() {
            if let Ok(state) = live.inner.try_lock()
                && !state.session.unread
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "等待 mark_session_read 更新内存未读态超时")?;

    // 放行 publish_lock：reserve_turn 写库失败返回 Err，mark_session_read 随即落盘 unread=false。
    drop(pub_guard);
    assert!(send_task.await?.is_err());
    let read_res = read_task.await??;
    assert!(!read_res.unread);

    let mem = m.get_session(&session.id).await?;
    let db = h.store.get_session(&session.id).await?.ok_or("会话缺失")?;
    assert!(!mem.unread && !db.unread);
    assert_eq!(mem.status, SessionStatus::Idle);
    assert_eq!(db.status, SessionStatus::Idle);

    m.shutdown_all().await;
    Ok(())
}
