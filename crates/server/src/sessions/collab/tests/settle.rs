//! 用协作脚本驱动精确复现不同终态，核对队列顺序与入库边界。

use mesh_protocol::{ApprovalDecision, ErrorCode, EventEnvelope, SessionStatus, TurnKind};
use tokio::sync::broadcast;

use super::*;
use crate::sessions::collab::CollabDispatch;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};

async fn block(h: &CollabHarness, sid: &str) -> TestResult<broadcast::Receiver<EventEnvelope>> {
    let mut rx = h.manager.subscribe();
    start_blocked(&h.manager, &mut rx, sid, "[BLOCK]").await?;
    Ok(rx)
}

async fn queue(h: &CollabHarness, sid: &str, text: &str) -> TestResult<String> {
    let (_, id) = h.manager.send_message(sid, text, Vec::new(), false).await?;
    Ok(id.ok_or("消息未入队")?)
}

#[tokio::test]
async fn committed_promotion_failure_holds_remaining_queues_until_resumed() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    queue(&h, &sid, "普通排队").await?;
    let id = queue(&h, &sid, "[LAUNCH_ERR]").await?;
    assert!(
        h.manager
            .send_system_message(&sid, "系统提醒".into())
            .await?
    );
    h.manager.promote_queued_message(&sid, &id).await?;
    for (expected_ok, expected_stop) in [(false, true), (false, false)] {
        let env = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(
            matches!(env.event, Event::TurnFinished {ok, interrupted, ..} if (ok, interrupted) == (expected_ok, expected_stop))
        );
    }
    // 驱动不可用类启动失败必须立即搁置剩余用户与系统队列、摘除死驱动，绝不连环烧光队列。
    let held = h.manager.get_session_detail(&sid, None).await?;
    assert!(held.queue_held);
    assert_eq!(held.queue.len(), 1);
    assert_eq!(held.queue[0].text, "普通排队");
    assert!(h.manager.driver_of(&sid).await.is_none());
    assert_eq!(*h.sent.lock().await, ["[BLOCK]", "[LAUNCH_ERR]"]);

    // 用户显式恢复队列后，不重放已提交的 [LAUNCH_ERR]，顺序执行剩余普通排队（带断流恢复）与系统提醒。
    h.manager.resume_queue(&sid).await?;
    for _ in 0..2 {
        let env = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(matches!(env.event, Event::TurnFinished { ok: true, .. }));
    }
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[0], "[BLOCK]");
    assert_eq!(sent[1], "[LAUNCH_ERR]");
    assert!(
        sent[2].contains("[用户未完成请求]\n[LAUNCH_ERR]") && sent[2].ends_with("普通排队"),
        "{}",
        sent[2]
    );
    assert_eq!(sent[3], "系统提醒");
    drop(sent);
    let page = h.manager.get_session_detail(&sid, None).await?;
    assert!(page.queue.is_empty());
    assert_eq!(
        page.events
            .iter()
            .filter(
                |env| matches!(&env.event, Event::UserMessage { text, .. } if text == "[LAUNCH_ERR]")
            )
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn cold_promotion_open_failure_commits_message_and_reports_failed_turn() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    let id = queue(&h, &sid, "冷启动提升").await?;
    h.manager.interrupt_session(&sid).await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    h.manager.sleep_session(&sid).await?;
    h.fail_open.store(true, Ordering::SeqCst);
    // 空闲提升走异步冷启动：不在 action 锁内等待拉起，立即返回；拉起失败以失败轮次呈现而非丢消息。
    h.manager.promote_queued_message(&sid, &id).await?;
    let failed = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(matches!(
        failed.event,
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            ..
        }
    ));
    let after = h.manager.get_session_detail(&sid, None).await?;
    assert!(after.queue.is_empty());
    assert_eq!(*h.sent.lock().await, ["[BLOCK]"]);
    assert_eq!(
        after
            .events
            .iter()
            .filter(
                |env| matches!(&env.event, Event::UserMessage { text, .. } if text == "冷启动提升")
            )
            .count(),
        1
    );
    assert_eq!(
        h.manager.get_session(&sid).await?.status,
        SessionStatus::Error
    );
    Ok(())
}

#[tokio::test]
async fn driver_exit_reopens_driver_and_runs_user_then_system() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    queue(&h, &sid, "[CRASH]").await?;
    queue(&h, &sid, "崩溃后继续").await?;
    assert!(
        h.manager
            .send_system_message(&sid, "系统提醒".into())
            .await?
    );
    h.manager
        .respond_approval(&sid, "ap-1", ApprovalDecision::Allow, None)
        .await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    let crash = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(
        matches!(crash.event, Event::TurnFinished { error: Some(err), .. } if err.code == ErrorCode::AgentExited)
    );
    for _ in 0..2 {
        let env = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(matches!(env.event, Event::TurnFinished { ok: true, .. }));
    }
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 4);
    // 崩溃恢复会为用户请求补入上一轮断流上下文。
    assert!(sent[2].ends_with("崩溃后继续"));
    assert_eq!(sent[3], "系统提醒");
    Ok(())
}

#[tokio::test]
async fn rejected_collab_upsert_rolls_back_start_and_preserves_system_work() -> TestResult {
    let h = setup().await?;
    let (_, child) = create_parent_and_child(&h, "子会话").await?;
    let m = &h.manager;
    let mut rx = m.subscribe();
    let live = m.live_for(&child).await?;
    let tid = Uuid::new_v4();
    {
        let _action = live.action.lock().await;
        live.ensure_driver(&m.engine).await?;
        live.inner
            .lock()
            .await
            .system_queue
            .push_back("系统提醒".into());
        // 模拟派发预检之后归属失效，由真实 SQLite 的协作写入校验拒绝。
        let dispatch = CollabDispatch {
            parent_id: "不存在的父会话".into(),
            turn_id: tid,
            round: 1,
        };
        let spec = TurnSpec::collab(TurnKind::Chat, "未投递", dispatch);
        assert!(
            launch_turn_as(&m.engine, &live, spec, LaunchMode::Warm)
                .await
                .is_err()
        );
    }
    let page = m.get_session_detail(&child, None).await?;
    assert!(!page.events.iter().any(|e|matches!(&e.event,Event::TurnStarted{turn_id,..}|Event::TurnFinished{turn_id,..} if *turn_id==tid.to_string())));
    assert_eq!(page.session.status, SessionStatus::Idle);
    assert!(h.sent.lock().await.is_empty());
    m.resume_queue(&child).await?;
    let done = wait_turn_finished(&mut rx, &child, None).await?;
    assert!(matches!(done.event, Event::TurnFinished { ok: true, .. }));
    assert_eq!(*h.sent.lock().await, ["系统提醒"]);
    assert_eq!(m.get_session(&child).await?.status, SessionStatus::Idle);
    Ok(())
}

#[tokio::test]
async fn failed_send_detaches_dirty_driver_without_waiting_for_the_idle_sweep() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let m = &h.manager;
    let live = m.live_for(&sid).await?;
    let _action = live.action.lock().await;
    live.ensure_driver(&m.engine).await?;
    live.inner.lock().await.mcp_dirty = true;
    let spec = TurnSpec::chat("[LAUNCH_ERR]", Vec::new(), true);
    assert!(
        launch_turn_as(&m.engine, &live, spec, LaunchMode::Warm)
            .await
            .is_err()
    );
    let state = live.inner.lock().await;
    assert!(state.driver.is_none() && !state.mcp_dirty);
    assert!(state.turn_id().is_none());
    assert_eq!(state.session.status, SessionStatus::Error);
    Ok(())
}

#[tokio::test]
async fn system_turn_after_disconnect_carries_unfinished_request_with_neutral_label() -> TestResult
{
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    queue(&h, &sid, "[CRASH]").await?;
    assert!(
        h.manager
            .send_system_message(&sid, "系统提醒".into())
            .await?
    );
    h.manager
        .respond_approval(&sid, "ap-1", ApprovalDecision::Allow, None)
        .await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    let crash = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(
        matches!(crash.event, Event::TurnFinished { error: Some(err), .. } if err.code == ErrorCode::AgentExited)
    );
    // AgentExited 异常退出后不再自动续跑 system_queue，保持 Held 状态等待用户后续操作。
    {
        let live = h.manager.live_for(&sid).await?;
        let _action = live.action.lock().await;
        let state = live.inner.lock().await;
        assert_eq!(state.gate, crate::sessions::queue_state::QueueGate::Held);
        assert_eq!(state.system_queue.len(), 1);
    }
    assert_eq!(h.sent.lock().await.len(), 2);

    // 搁置态下新到达的系统唤醒必须被拒绝（Busy），避免绕过 QueueGate::Held 乱序抢跑并饿死已入队 system_queue。
    assert!(matches!(
        h.manager
            .send_system_message(&sid, "显式系统提醒".into())
            .await,
        Err(crate::sessions::SessionError::Busy)
    ));
    assert_eq!(h.sent.lock().await.len(), 2);

    // 用户后续发新消息才解闸，携带未完成请求并按序补跑此前因 AgentExited 搁置的「系统提醒」。
    h.manager
        .send_message(&sid, "用户继续", Vec::new(), false)
        .await?;
    for _ in 0..2 {
        let done = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(matches!(done.event, Event::TurnFinished { ok: true, .. }));
    }
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 4);
    assert!(sent[2].contains("[用户未完成请求]\n[CRASH]"), "{}", sent[2]);
    assert!(sent[2].ends_with("用户继续"));
    assert_eq!(sent[3], "系统提醒");
    drop(sent);

    // 单独验证无搁置队列时断流后的系统唤醒轮携带未完成用户请求且使用中性标签 `[本轮最新输入]`。
    let (sid2, _) = create_parent_and_child(&h, "中性标签子会话").await?;
    let mut rx2 = h.manager.subscribe();
    h.manager
        .send_message(&sid2, "[CRASH]", Vec::new(), false)
        .await?;
    let crash2 = wait_turn_finished(&mut rx2, &sid2, None).await?;
    assert!(
        matches!(crash2.event, Event::TurnFinished { error: Some(err), .. } if err.code == ErrorCode::AgentExited)
    );
    assert!(
        !h.manager
            .send_system_message(&sid2, "显式系统提醒".into())
            .await?
    );
    let done2 = wait_turn_finished(&mut rx2, &sid2, None).await?;
    assert!(matches!(done2.event, Event::TurnFinished { ok: true, .. }));
    let sent = h.sent.lock().await;
    let last = sent.last().map(String::as_str).unwrap_or_default();
    assert!(last.contains("[用户未完成请求]\n[CRASH]"), "{last}");
    assert!(last.ends_with("[本轮最新输入]\n显式系统提醒"), "{last}");
    Ok(())
}

#[tokio::test]
async fn read_collab_turn_survives_over_8192_non_text_events_without_losing_tail() -> TestResult {
    let h = setup().await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "长轮次子会话").await?;
    let turn_id = Uuid::new_v4().to_string();
    let start = h
        .store
        .append_event(
            Some(&child_id),
            Event::TurnStarted {
                turn_id: turn_id.clone(),
                kind: TurnKind::Chat,
            },
        )
        .await?;
    // 写入 8500 条高频非正文思考事件，远超 32 页 × 256 = 8192 条上限。
    for _ in 0..8_500 {
        h.store
            .append_event(
                Some(&child_id),
                Event::ThinkingDelta {
                    text: "t".to_owned(),
                },
            )
            .await?;
    }
    h.store
        .append_event(
            Some(&child_id),
            Event::TextDelta {
                text: "FINAL-ANSWER".to_owned(),
            },
        )
        .await?;
    let end = h
        .store
        .append_event(
            Some(&child_id),
            Event::TurnFinished {
                turn_id: turn_id.clone(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
            },
        )
        .await?;
    h.store
        .upsert_collab_turn(&mesh_protocol::CollabTurn {
            turn_id: turn_id.clone(),
            parent_id: parent_id.clone(),
            child_id: child_id.clone(),
            round: 1,
            status: CollabTurnStatus::Done,
            start_seq: Some(start.seq),
            end_seq: Some(end.seq),
            error: None,
            handled_at: None,
            created_at: 10,
            finished_at: Some(20),
        })
        .await?;
    let snap = h
        .manager
        .read_collab_turn(&parent_id, &child_id, Some(&turn_id), None)
        .await?;
    assert_eq!(snap.text, "FINAL-ANSWER");
    assert!(!snap.truncated);
    Ok(())
}

#[tokio::test]
async fn restore_parent_skips_zero_turn_orphan_child_and_archive_owned_child_handles_terminal()
-> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (parent_id, real_child) = create_parent_and_child(&h, "正常子会话").await?;
    let orphan_child =
        create_child(&h, &parent_id, "孤儿子会话", "mock-a", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    // 正常子会话先完成第 1 轮（Done 未处理），再进入第 2 轮（Running）。
    let t_done = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &real_child, t_done, "done-round")
        .await?;
    wait_turn_finished(&mut rx, &real_child, Some(&t_done.to_string())).await?;
    let t_run = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &real_child, t_run, "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(real_child.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;

    // P2-7: 单独归档子会话时，已终态 Done 轮次须经 mark_collab_turns_handled 标已处理，Running 变 Interrupted。
    h.manager
        .archive_owned_child(&parent_id, &real_child)
        .await?;
    let done_row = h
        .store
        .get_collab_turn(&parent_id, &real_child, Some(&t_done.to_string()))
        .await?
        .ok_or("缺少已完成轮次")?;
    assert_eq!(done_row.status, CollabTurnStatus::Done);
    assert!(done_row.handled_at.is_some(), "终态未处理轮次必须标已处理");
    let run_row = h
        .store
        .get_collab_turn(&parent_id, &real_child, Some(&t_run.to_string()))
        .await?
        .ok_or("缺少中断轮次")?;
    assert_eq!(run_row.status, CollabTurnStatus::Interrupted);
    assert!(
        run_row.end_seq.is_some(),
        "闭合运行中协作轮次必须回填 end_seq"
    );
    assert!(run_row.handled_at.is_some());
    assert!(
        h.store
            .list_collab_turns(&parent_id, Some(&real_child), true)
            .await?
            .is_empty()
    );

    // P2-6: 孤儿子会话（0 协作轮次、0 对话事件）被单独归档后，归档再恢复父会话时不得被复活。
    h.manager
        .archive_owned_child(&parent_id, &orphan_child)
        .await?;
    assert!(h.manager.archive_session(&parent_id, true).await?.archived);
    assert!(!h.manager.archive_session(&parent_id, false).await?.archived);
    assert!(
        !h.manager.get_session(&real_child).await?.archived,
        "有协作轮次的子会话应随父恢复"
    );
    assert!(
        h.manager.get_session(&orphan_child).await?.archived,
        "0 协作轮次的孤儿子会话不得被父恢复复活"
    );
    Ok(())
}

#[tokio::test]
async fn failed_collab_commit_rolls_back_session_and_finish_event() -> TestResult {
    let h = setup().await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "子会话").await?;
    let turn_id = Uuid::new_v4().to_string();
    h.store
        .upsert_collab_turn(&mesh_protocol::CollabTurn {
            turn_id: turn_id.clone(),
            parent_id: parent_id.clone(),
            child_id: child_id.clone(),
            round: 1,
            status: CollabTurnStatus::Running,
            start_seq: Some(1),
            end_seq: None,
            error: None,
            handled_at: None,
            created_at: 10,
            finished_at: None,
        })
        .await?;
    let child_session = h.manager.get_session(&child_id).await?;
    h.store.test_collab_sql("CREATE TRIGGER reject_finish BEFORE UPDATE ON collab_turns WHEN NEW.status='done' BEGIN SELECT RAISE(ABORT,'finish'); END").await?;
    let finished = crate::sessions::live::FinishedTurn {
        receipts: Vec::new(),
        rev: 1,
        session: child_session,
        turn_id: turn_id.clone(),
        duration_ms: 5,
        wait_ms: 0,
        model_label: "mock-a".into(),
        provider: ProviderKind::Mock,
        emit_compact_boundary: false,
        git_base_sha: None,
    };
    let outcome = crate::sessions::turn::TurnOutcome {
        ok: true,
        interrupted: false,
        error: None,
        usage: None,
        git_base_sha: None,
        git_head_sha: None,
    };
    let live = h.manager.live_for(&child_id).await?;
    // 停机的最后一次提交仍必须执行真实事务，失败时向上传递错误并完整回滚。
    h.manager.shutdown_all().await;
    let res = crate::sessions::collab::settle_turn_atomic(
        &h.manager.engine,
        &live,
        &finished,
        None,
        outcome,
        Some(crate::sessions::collab::CollabFinish {
            parent_id: &parent_id,
            force_handled: false,
        }),
    )
    .await;
    h.store
        .test_collab_sql("DROP TRIGGER reject_finish")
        .await?;
    let events = h
        .store
        .list_session_events_range_by_types(&child_id, None, None, &["turn_finished"], 10)
        .await?;
    assert!(events.is_empty(), "失败事务不得留下孤立的结束事件");
    assert!(
        matches!(res,Err(crate::sessions::SessionError::Storage(ref detail)) if detail.contains("finish")),
        "触发器导致的事务失败必须向上报错"
    );
    let turn = h
        .store
        .get_collab_turn(&parent_id, &child_id, Some(&turn_id))
        .await?
        .ok_or("缺少协作轮次")?;
    assert_eq!(
        turn.status,
        CollabTurnStatus::Running,
        "TurnFinished 未落盘时不得静默写入未广播的 Done 状态"
    );
    Ok(())
}
