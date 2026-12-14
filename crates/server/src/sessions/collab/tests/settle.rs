//! 用协作脚本驱动精确复现不同终态，核对队列顺序与入库边界。

use mesh_protocol::{ErrorCode, SessionStatus, TurnKind};

use super::*;
use crate::sessions::collab::CollabDispatch;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};

async fn block(h: &CollabHarness, sid: &str) -> TestResult<broadcast::Receiver<EventEnvelope>> {
    let mut rx = h.manager.subscribe();
    h.manager
        .send_message(sid, "[BLOCK]", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |env| {
        matches!(&env.event, Event::ApprovalRequested { .. })
    })
    .await?;
    Ok(rx)
}

async fn queue(h: &CollabHarness, sid: &str, text: &str) -> TestResult<String> {
    let (_, id) = h.manager.send_message(sid, text, Vec::new(), false).await?;
    Ok(id.ok_or("消息未入队")?)
}

#[tokio::test]
async fn committed_promotion_failure_is_not_replayed_and_drains_both_queues() -> TestResult {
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
    for (expected_ok, expected_stop) in
        [(false, true), (false, false), (true, false), (true, false)]
    {
        let env = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(
            matches!(env.event, Event::TurnFinished {ok, interrupted, ..} if (ok, interrupted) == (expected_ok, expected_stop))
        );
    }
    assert_eq!(
        *h.sent.lock().await,
        ["[BLOCK]", "[LAUNCH_ERR]", "普通排队", "系统提醒"]
    );
    let page = h.manager.get_session_detail(&sid, None, None).await?;
    assert!(page.queue.is_empty());
    assert_eq!(page.events.iter().filter(|env| matches!(&env.event, Event::UserMessage { text, .. } if text == "[LAUNCH_ERR]")).count(), 1);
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
    let after = h.manager.get_session_detail(&sid, None, None).await?;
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
        .respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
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
async fn rejected_collab_upsert_finishes_reserved_turn_and_runs_pending_system_work() -> TestResult
{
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
    let failed = wait_turn_finished(&mut rx, &child, Some(&tid.to_string())).await?;
    assert!(matches!(
        failed.event,
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            ..
        }
    ));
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
        .respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
        .await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    let crash = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(
        matches!(crash.event, Event::TurnFinished { error: Some(err), .. } if err.code == ErrorCode::AgentExited)
    );
    // 断流后先跑的是系统唤醒轮：它不能耗掉未完成用户请求的续接边界。
    let done = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(matches!(done.event, Event::TurnFinished { ok: true, .. }));
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 3);
    assert!(sent[2].contains("[用户未完成请求]\n[CRASH]"), "{}", sent[2]);
    assert!(sent[2].ends_with("[本轮最新输入]\n系统提醒"), "{}", sent[2]);
    Ok(())
}
