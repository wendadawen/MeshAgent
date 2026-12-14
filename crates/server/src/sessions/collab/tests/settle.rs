//! 用协作脚本驱动精确复现不同终态，核对队列顺序与入库边界。

use mesh_protocol::{ErrorCode, SessionStatus, TurnKind};

use super::*;
use crate::sessions::collab::CollabDispatch;
use crate::sessions::turn::{begin_chat_turn, begin_collab_turn};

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
async fn failed_open_before_promotion_preserves_the_complete_message() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    let id = queue(&h, &sid, "保留原条目").await?;
    h.manager.interrupt_session(&sid).await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    h.manager.sleep_session(&sid).await?;
    let before = h.manager.get_session_detail(&sid, None, None).await?;
    h.fail_open.store(true, Ordering::SeqCst);
    assert!(h.manager.promote_queued_message(&sid, &id).await.is_err());
    let after = h.manager.get_session_detail(&sid, None, None).await?;
    assert_eq!(before.queue, after.queue);
    assert_eq!(*h.sent.lock().await, ["[BLOCK]"]);
    assert!(
        !after.events.iter().any(
            |env| matches!(&env.event, Event::UserMessage { text, .. } if text == "保留原条目")
        )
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
        assert!(
            begin_collab_turn(&m.engine, &live, TurnKind::Chat, "未投递", dispatch)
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
    assert!(
        begin_chat_turn(&m.engine, &live, "[LAUNCH_ERR]", Vec::new(), true)
            .await
            .is_err()
    );
    let state = live.inner.lock().await;
    assert!(state.driver.is_none() && !state.mcp_dirty);
    assert!(state.turn_id().is_none());
    assert_eq!(state.session.status, SessionStatus::Error);
    Ok(())
}
